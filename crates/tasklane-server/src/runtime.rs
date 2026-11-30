//! Long-running tasks: workers, reaper, sync loop. All stop on the shutdown signal.
//! `drain` is the ordered shutdown (docs/design/08-restart-and-disk.md).

use std::sync::Arc;
use std::time::Duration;

use std::time::Instant;

use tasklane_orchestrator::{Orchestrator, RunResult};
use tokio::sync::watch;

use crate::config::Role;
use crate::leader::{Leadership, Timing, LEADER_KEY};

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

/// `instance_id` made once per process: the lease owner and the name under which a change to the
/// connections is recorded.
pub fn process_id() -> &'static str {
    static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ID.get_or_init(instance_id)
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

/// What one process runs in the background, by role.
pub struct Background {
    pub role: Role,
    pub workers: usize,
    pub retention_days: i64,
    pub sync_every: Duration,
    pub database_url: String,
    pub leader_timing: Timing,
    pub chat: Option<Arc<crate::chat::ChatBridge>>,
}

/// Start what the role asks for. `web` starts nothing: it claims no job and holds no lock. `worker` and
/// `all` start the workers and the reaper (safe in every process) and contend for leadership; the
/// loops that must run once (sync, pull-request feedback, housekeeping, chat) wait for it.
pub fn spawn_background(
    b: Background,
    orch: &Arc<Orchestrator>,
    stop: &watch::Receiver<bool>,
) -> Vec<tokio::task::JoinHandle<()>> {
    if !b.role.runs_jobs() {
        return vec![];
    }
    let (leader, leader_task) =
        Leadership::spawn(b.database_url, LEADER_KEY, b.leader_timing, stop.clone());
    let mut tasks = spawn_workers(orch, b.workers, stop);
    tasks.push(leader_task);
    tasks.push(spawn_reaper(orch, stop));
    tasks.push(spawn_housekeeping(orch, b.retention_days, &leader, stop));
    tasks.push(spawn_sync(orch, b.sync_every, &leader, stop));
    tasks.push(spawn_report(orch, Duration::from_secs(60), &leader, stop));
    tasks.push(spawn_status(orch, Duration::from_secs(5), &leader, stop));
    if let Some(bridge) = b.chat {
        tasks.push(spawn_chat(bridge, &leader, stop));
    }
    tasks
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

/// Returns jobs whose lease ran out to the queue. Safe in every process at once.
pub fn spawn_reaper(
    orch: &Arc<Orchestrator>,
    stop: &watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    let (orch, mut stop) = (orch.clone(), stop.clone());
    tokio::spawn(async move {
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
            if sleep_or_stop(Duration::from_secs(30), &mut stop).await {
                return;
            }
        }
    })
}

/// Pull-request feedback every two minutes and housekeeping every hour (leftover checkouts, stale
/// tickets, old bookkeeping rows). Only the leader does either; a process that becomes the leader
/// starts with both at once.
pub fn spawn_housekeeping(
    orch: &Arc<Orchestrator>,
    retention_days: i64,
    leader: &Leadership,
    stop: &watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    let (orch, mut leader, mut stop) = (orch.clone(), leader.clone(), stop.clone());
    tokio::spawn(async move {
        let mut last_feedback: Option<Instant> = None;
        let mut last_house: Option<Instant> = None;
        loop {
            if !leader.wait_leader(&mut stop).await {
                return;
            }
            let due =
                |last: Option<Instant>, every: Duration| last.is_none_or(|t| t.elapsed() >= every);
            if due(last_feedback, Duration::from_secs(120)) {
                last_feedback = Some(Instant::now());
                if let Err(e) = orch.sync_pr_feedback().await {
                    eprintln!("pr feedback: {e}");
                }
            }
            if due(last_house, Duration::from_secs(3600)) && leader.is_leader() {
                last_house = Some(Instant::now());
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

/// Pulls changes from the ticket source. Only the leader does it.
pub fn spawn_sync(
    orch: &Arc<Orchestrator>,
    every: Duration,
    leader: &Leadership,
    stop: &watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    let (orch, mut leader, mut stop) = (orch.clone(), leader.clone(), stop.clone());
    tokio::spawn(async move {
        loop {
            if !leader.wait_leader(&mut stop).await {
                return;
            }
            // nothing to sync until a ticket source is connected; stay quiet instead of logging an error every minute
            if orch.source_configured().await {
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
            }
            if sleep_or_stop(every, &mut stop).await {
                return;
            }
        }
    })
}

/// Keeps each ticket's status comment up to date (docs/design/10-quiet-notifications.md). Only the leader does it, so
/// two processes never edit the same comment. Each round costs O(log n + C) for the C tickets that changed since the
/// last one, not a pass over all tickets.
pub fn spawn_status(
    orch: &Arc<Orchestrator>,
    every: Duration,
    leader: &Leadership,
    stop: &watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    let (orch, mut leader, mut stop) = (orch.clone(), leader.clone(), stop.clone());
    tokio::spawn(async move {
        loop {
            if !leader.wait_leader(&mut stop).await {
                return;
            }
            if leader.is_leader() && orch.source_configured().await {
                if let Err(e) = orch.sweep_status().await {
                    eprintln!("status comments: {e}");
                }
            }
            if sleep_or_stop(every, &mut stop).await {
                return;
            }
        }
    })
}

/// The daily operations report (docs/design/08-restart-and-disk.md, D4). Only the leader looks at the clock:
/// the first tick after `TASKLANE_REPORT_HOUR` opens the day's issue (and nothing else does while the steward
/// or `TASKLANE_OPS_REPO` is not set). A failed attempt is tried again after 15 minutes, never sooner.
pub fn spawn_report(
    orch: &Arc<Orchestrator>,
    every: Duration,
    leader: &Leadership,
    stop: &watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    let (orch, mut leader, mut stop) = (orch.clone(), leader.clone(), stop.clone());
    tokio::spawn(async move {
        loop {
            if !leader.wait_leader(&mut stop).await {
                return;
            }
            if leader.is_leader() {
                use tasklane_orchestrator::steward::report::ReportOutcome;
                match orch.report_tick().await {
                    ReportOutcome::Opened(issue) => eprintln!("ops report: opened issue {issue}"),
                    ReportOutcome::Failed(why) => eprintln!("ops report: {why}"),
                    _ => {}
                }
            }
            if sleep_or_stop(every, &mut stop).await {
                return;
            }
        }
    })
}

/// The chat bridge (it polls the chat service and announces approvals and outcomes) runs only in the
/// leader. It is stopped when leadership is lost and started again when it comes back.
pub fn spawn_chat(
    bridge: Arc<crate::chat::ChatBridge>,
    leader: &Leadership,
    stop: &watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    let (mut leader, mut stop) = (leader.clone(), stop.clone());
    tokio::spawn(async move {
        while leader.wait_leader(&mut stop).await {
            let (run_stop_tx, run_stop_rx) = watch::channel(false);
            let run = tokio::spawn(bridge.clone().run(run_stop_rx));
            leader.wait_lost(&mut stop).await;
            let _ = run_stop_tx.send(true);
            let _ = run.await;
        }
    })
}
