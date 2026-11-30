//! The cleaner as part of the daemon: look at free space, run a pass when it is due or the disk is filling.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::watch;

use super::disk;
use super::executor::{run_pass, GcError, PassOpts, PassOutcome};
use super::planner::Scope;
use super::watermark::DiskState;
use super::GcMode;
use crate::ctx::Orchestrator;

impl Orchestrator {
    pub(crate) fn gc_df_path(&self) -> PathBuf {
        self.cfg
            .gc
            .df_path
            .clone()
            .unwrap_or_else(|| self.cfg.data_dir.clone())
    }

    /// Read the free space now and update the state. `None` when `df` gave nothing usable.
    pub async fn gc_look(&self) -> Option<DiskState> {
        let free = disk::free_bytes(&self.gc_df_path()).await?;
        Some(self.cfg.gc.live.observe(free, &self.cfg.gc.marks))
    }

    /// One pass. `scope` of `None` takes what the current disk state allows. `plan_only` writes the plan and
    /// deletes nothing, whatever `TASKLANE_GC` says (the console's "run now" button).
    pub async fn gc_pass(
        &self,
        scope: Option<Scope>,
        trigger: &str,
        actor: &str,
        plan_only: bool,
        stop: Option<&watch::Receiver<bool>>,
    ) -> Result<PassOutcome, GcError> {
        let gc = &self.cfg.gc;
        if gc.mode == GcMode::Off {
            return Ok(PassOutcome::Off);
        }
        let state = gc.live.state();
        let mut opts = PassOpts::new(
            gc.mode == GcMode::On && !plan_only,
            scope.unwrap_or_else(|| state.scope()),
            trigger,
        );
        opts.actor = actor.into();
        opts.state = state.as_str().into();
        opts.mode = gc.mode.as_str().into();
        opts.pause = gc.pause;
        opts.df_path = self.gc_df_path();
        // With an operations repository a plan that finds something becomes an issue, and what needs a
        // person waits for the approval (docs/design/08, part D). A plan-only pass never deletes either way.
        if opts.execute && gc.ops_repo.is_some() {
            return self.gc_pass_ops(opts, stop).await;
        }
        run_pass(&self.pool, &gc.docker, &gc.policy, &opts, stop).await
    }

    /// Old plans: a plan nobody executed is kept three days, a pass that deleted something thirty.
    pub(crate) async fn gc_forget_old_runs(&self) {
        let _ = sqlx::query(
            "DELETE FROM gc_runs WHERE status <> 'awaiting' AND (started_at < now() - interval '30 days'
             OR (NOT executed AND started_at < now() - interval '3 days'))",
        )
        .execute(&self.pool)
        .await;
    }

    /// The cleaner's loop: a cheap look at free space every few minutes, a pass at once when the disk got
    /// worse (to soft or beyond) and a pass every hour regardless. Does nothing when `TASKLANE_GC=off`.
    pub fn spawn_gc(self: &Arc<Self>, stop: watch::Receiver<bool>) -> tokio::task::JoinHandle<()> {
        let o = self.clone();
        let mut stop = stop;
        tokio::spawn(async move {
            if o.cfg.gc.mode == GcMode::Off {
                return;
            }
            let gc_every = o.cfg.gc.check_every;
            let hourly = o.cfg.gc.pass_every;
            if sleep_or_stop(o.cfg.gc.first_after, &mut stop).await {
                return;
            }
            let mut prev = DiskState::Ok;
            let mut last_pass: Option<Instant> = None;
            loop {
                let state = o.gc_look().await;
                let worse = state.is_some_and(|s| s > prev && s >= DiskState::Soft);
                let due = last_pass.is_none_or(|t| t.elapsed() >= hourly);
                if o.cfg.gc.ops_repo.is_some() {
                    // results and closings that did not reach an issue yet
                    o.gc_settle_issues().await;
                }
                if worse || due {
                    let trigger = if worse { "watermark" } else { "hourly" };
                    last_pass = Some(Instant::now());
                    match o.gc_pass(None, trigger, "gc", false, Some(&stop)).await {
                        Ok(PassOutcome::Ran(r)) => {
                            if r.status == "failed" && o.cfg.gc.ops_repo.is_some() {
                                // the issue could not be opened: nothing was deleted, try again on the next tick
                                last_pass = None;
                            }
                            if r.deleted + r.failed + r.skipped > 0 || r.status == "failed" {
                                eprintln!(
                                    "gc ({trigger}, disk {}): {} planned, {} deleted, {} skipped, {} failed, {}",
                                    o.cfg.gc.live.state().as_str(),
                                    r.planned,
                                    r.deleted,
                                    r.skipped,
                                    r.failed,
                                    r.status
                                );
                            }
                        }
                        Ok(_) => {}
                        Err(e) => eprintln!("gc: {e}"),
                    }
                    o.gc_forget_old_runs().await;
                }
                if let Some(s) = state {
                    prev = s;
                }
                if sleep_or_stop(gc_every, &mut stop).await {
                    return;
                }
            }
        })
    }
}

async fn sleep_or_stop(d: Duration, stop: &mut watch::Receiver<bool>) -> bool {
    if *stop.borrow() {
        return true;
    }
    tokio::select! {
        _ = tokio::time::sleep(d) => false,
        _ = stop.changed() => true,
    }
}
