//! Long-running tasks: workers, reaper, sync loop. All stop on the shutdown signal.
//! `drain` is the ordered shutdown (docs/design/08-restart-and-disk.md).

use std::sync::Arc;
use std::time::Duration;

use tasklane_orchestrator::{Orchestrator, RunResult};
use tokio::sync::watch;

/// The console's own approver identity (one admin token = one owner).
pub async fn ensure_admin(pool: &sqlx::PgPool) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO principals (channel, ref, role) VALUES ('console', 'admin', 'owner') ON CONFLICT (channel, ref) DO NOTHING")
        .execute(pool)
        .await?;
    Ok(())
}

async fn sleep_or_stop(d: Duration, stop: &mut watch::Receiver<bool>) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(d) => false,
        _ = stop.changed() => true,
    }
}

/// A name for this process that no other process shares: `host-pid-random8`. A lease held under it can
/// be told from one held by an older daemon that had the same pid (a container's pid is always small).
pub fn instance_id() -> String {
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .or_else(|| std::env::var("HOSTNAME").ok())
        .unwrap_or_default();
    let host: String = host
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'))
        .take(32)
        .collect();
    let mut b = [0u8; 4];
    let _ = getrandom::fill(&mut b);
    let rnd: String = b.iter().map(|x| format!("{x:02x}")).collect();
    let host = if host.is_empty() { "host" } else { &host };
    format!("{host}-{}-{rnd}", std::process::id())
}

/// What a shutdown did.
#[derive(Debug, PartialEq, Eq)]
pub struct DrainReport {
    /// The deadline passed with work still running, so it was cancelled and given back.
    pub interrupted: bool,
    /// Tasks that had not ended even after that, and were aborted.
    pub aborted: usize,
}

/// Ordered shutdown of the background tasks: (1) stop claiming and tell the loops to stop,
/// (2) wait up to `grace` for runs in flight, (3) cancel what is still running and hand it back to
/// the queue (`defer`: no attempt used), (4) the caller closes HTTP after this returns.
pub async fn drain(
    orch: &Arc<Orchestrator>,
    stop: &watch::Sender<bool>,
    mut tasks: Vec<tokio::task::JoinHandle<()>>,
    grace: Duration,
) -> DrainReport {
    orch.begin_drain();
    let _ = stop.send(true);
    async fn all(tasks: &mut [tokio::task::JoinHandle<()>]) {
        for t in tasks.iter_mut() {
            let _ = t.await;
        }
    }
    if tokio::time::timeout(grace, all(&mut tasks)).await.is_ok() {
        return DrainReport {
            interrupted: false,
            aborted: 0,
        };
    }
    eprintln!(
        "shutdown: work still running after {}s; cancelling it and giving it back to the queue",
        grace.as_secs()
    );
    orch.interrupt_running();
    // the cancelled jobs need a moment to stop their engine run and write the defer
    let mut aborted = 0;
    if tokio::time::timeout(Duration::from_secs(30), all(&mut tasks))
        .await
        .is_err()
    {
        for t in tasks.iter().filter(|t| !t.is_finished()) {
            t.abort();
            aborted += 1;
        }
    }
    DrainReport {
        interrupted: true,
        aborted,
    }
}

pub fn spawn_workers(
    orch: &Arc<Orchestrator>,
    n: usize,
    stop: &watch::Receiver<bool>,
) -> Vec<tokio::task::JoinHandle<()>> {
    (0..n)
        .map(|i| {
            let (orch, mut stop) = (orch.clone(), stop.clone());
            tokio::spawn(async move {
                loop {
                    if *stop.borrow() {
                        return;
                    }
                    let wait = match orch.run_one().await {
                        Ok(RunResult::Idle) => Duration::from_secs(2),
                        Ok(RunResult::Waiting) | Ok(RunResult::Retried) => {
                            Duration::from_millis(500)
                        }
                        Ok(_) => Duration::from_millis(50),
                        Err(e) => {
                            eprintln!("worker {i}: {e}");
                            Duration::from_secs(5)
                        }
                    };
                    if sleep_or_stop(wait, &mut stop).await {
                        return;
                    }
                }
            })
        })
        .collect()
}

pub fn spawn_reaper(
    orch: &Arc<Orchestrator>,
    retention_days: i64,
    stop: &watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    let (orch, mut stop) = (orch.clone(), stop.clone());
    tokio::spawn(async move {
        let mut tick: u64 = 0;
        loop {
            match orch.queue().reap_detailed().await {
                Ok((r, dead)) => {
                    if r.requeued + r.failed > 0 {
                        eprintln!("reaper: {} requeued, {} failed", r.requeued, r.failed);
                    }
                    for (job, ticket) in dead {
                        if let Err(e) = orch
                            .fail_orphaned(job, ticket, "the worker died or hung on every attempt")
                            .await
                        {
                            eprintln!("reaper: ticket {ticket}: {e}");
                        }
                    }
                }
                Err(e) => eprintln!("reaper: {e}"),
            }
            tick += 1;
            if tick % 4 == 1 {
                // every two minutes: changes people asked for on pull requests
                if let Err(e) = orch.sync_pr_feedback().await {
                    eprintln!("pr feedback: {e}");
                }
            }
            if tick % 120 == 1 {
                // hourly housekeeping: leftover checkouts and old bookkeeping rows
                orch.sweep_workspaces().await;
                if let Err(e) = orch.close_stale().await {
                    eprintln!("stale tickets: {e}");
                }
                if let Err(e) = orch.prune_old_rows(retention_days).await {
                    eprintln!("housekeeping: {e}");
                }
            }
            if sleep_or_stop(Duration::from_secs(30), &mut stop).await {
                return;
            }
        }
    })
}

pub fn spawn_sync(
    orch: &Arc<Orchestrator>,
    every: Duration,
    stop: &watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    let (orch, mut stop) = (orch.clone(), stop.clone());
    tokio::spawn(async move {
        loop {
            // nothing to sync until a ticket source is connected; stay quiet instead of logging an error every minute
            if !orch.source_configured().await {
                if sleep_or_stop(every, &mut stop).await {
                    return;
                }
                continue;
            }
            match orch.sync_once().await {
                Ok(r) if r.tickets_created + r.tickets_resumed > 0 => {
                    eprintln!(
                        "sync: {} services, {} new tickets, {} resumed",
                        r.services_seen, r.tickets_created, r.tickets_resumed
                    )
                }
                Ok(_) => {}
                Err(e) => eprintln!("sync: {e}"),
            }
            if sleep_or_stop(every, &mut stop).await {
                return;
            }
        }
    })
}
