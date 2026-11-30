//! One cleaning pass: plan, store the plan, then (only when allowed) delete item by item.
//!
//! * Only one daemon runs a pass at a time: a Postgres advisory lock on a connection of its own, which
//!   Postgres releases when the connection dies.
//! * The plan is written to `gc_runs` and `gc_items` before anything is deleted.
//! * Immediately before each delete the item is checked again against what containers hold now. A protected
//!   item is skipped and recorded as skipped, whatever the plan said.
//! * No force, one delete at a time with a pause, and a failure is recorded and the pass goes on.

use std::time::Duration;

use serde_json::json;
use sqlx::PgPool;
use tokio::sync::watch;

use super::disk::free_bytes;
use super::docker::{DockerApi, DockerError, Inventory};
use super::planner::{plan, Class, Item, Policy, Protected, Scope};

/// Key of the advisory lock every pass takes (the bytes of "tasklane" read as a number, then "gc").
pub const LOCK_KEY: i64 = 0x7461_736b_6c67_6300;

#[derive(Debug, Clone)]
pub struct PassOpts {
    /// Delete after planning. False: write the plan and stop (dry mode, and "run now (plan only)").
    pub execute: bool,
    pub scope: Scope,
    /// `hourly`, `watermark` or `manual`.
    pub trigger: String,
    /// Who asked, for the audit trail.
    pub actor: String,
    /// The disk state when the pass started (`ok`, `soft`, `hard`, `critical`).
    pub state: String,
    /// The setting the daemon runs with (`dry` or `on`), for the record.
    pub mode: String,
    /// Wait this long after each delete.
    pub pause: Duration,
    /// Where to measure free space before and after.
    pub df_path: std::path::PathBuf,
    /// Seconds since the epoch; tests fix it.
    pub now: Option<i64>,
}

impl PassOpts {
    pub fn new(execute: bool, scope: Scope, trigger: &str) -> PassOpts {
        PassOpts {
            execute,
            scope,
            trigger: trigger.into(),
            actor: "gc".into(),
            state: "ok".into(),
            mode: if execute { "on" } else { "dry" }.into(),
            pause: Duration::from_millis(500),
            df_path: std::env::temp_dir(),
            now: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PassResult {
    pub run_id: i64,
    pub status: String,
    pub planned: usize,
    pub planned_bytes: u64,
    pub deleted: usize,
    pub deleted_bytes: u64,
    pub skipped: usize,
    pub failed: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PassOutcome {
    /// `TASKLANE_GC=off`.
    Off,
    /// Another daemon (or another pass of this one) holds the lock; nothing was done.
    Busy,
    Ran(PassResult),
}

#[derive(Debug, thiserror::Error)]
pub enum GcError {
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

pub(crate) fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub(crate) async fn audit(pool: &PgPool, actor: &str, action: &str, detail: serde_json::Value) {
    let _ = sqlx::query("INSERT INTO audit_events (actor, action, detail) VALUES ($1, $2, $3)")
        .bind(actor)
        .bind(action)
        .bind(detail)
        .execute(pool)
        .await;
}

/// Run one pass. `stop` ends the deleting early (the daemon is shutting down).
pub async fn run_pass<D: DockerApi>(
    pool: &PgPool,
    docker: &D,
    policy: &Policy,
    opts: &PassOpts,
    stop: Option<&watch::Receiver<bool>>,
) -> Result<PassOutcome, GcError> {
    // The lock lives and dies with this connection: it is taken out of the pool so that a pass that is
    // cancelled half way cannot hand a pooled session that still holds the lock to someone else.
    let mut conn = pool.acquire().await?.detach();
    let got: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
        .bind(LOCK_KEY)
        .fetch_one(&mut conn)
        .await?;
    if !got {
        return Ok(PassOutcome::Busy);
    }
    let free_before = free_bytes(&opts.df_path).await;
    let run_id: i64 = sqlx::query_scalar(
        "INSERT INTO gc_runs (mode, scope, trigger, actor, state, executed, free_before)
         VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING id",
    )
    .bind(&opts.mode)
    .bind(opts.scope.as_str())
    .bind(&opts.trigger)
    .bind(&opts.actor)
    .bind(&opts.state)
    .bind(opts.execute)
    .bind(free_before.map(|v| v as i64))
    .fetch_one(pool)
    .await?;
    let result = work(pool, docker, policy, opts, stop, run_id).await;
    let free_after = free_bytes(&opts.df_path).await;
    let out = match result {
        Ok(r) => {
            sqlx::query("UPDATE gc_runs SET finished_at = now(), free_after = $2 WHERE id = $1")
                .bind(run_id)
                .bind(free_after.map(|v| v as i64))
                .execute(pool)
                .await?;
            r
        }
        Err(e) => {
            let msg: String = e.to_string().chars().take(500).collect();
            sqlx::query(
                "UPDATE gc_runs SET finished_at = now(), free_after = $2, status = 'failed', error = $3 WHERE id = $1",
            )
            .bind(run_id)
            .bind(free_after.map(|v| v as i64))
            .bind(&msg)
            .execute(pool)
            .await?;
            PassResult {
                run_id,
                status: "failed".into(),
                planned: 0,
                planned_bytes: 0,
                deleted: 0,
                deleted_bytes: 0,
                skipped: 0,
                failed: 0,
            }
        }
    };
    let _ = sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(LOCK_KEY)
        .execute(&mut conn)
        .await;
    Ok(PassOutcome::Ran(out))
}

/// A plan, written to `gc_runs` and `gc_items`.
pub(crate) struct Planned {
    pub plan: super::planner::Plan,
    /// `gc_items.id` of each item, in plan order.
    pub ids: Vec<i64>,
    pub bytes: u64,
}

/// Collect, plan and store the plan (nothing is deleted here). The item rows keep what the re-check and the
/// approval need: image id, tags, cache keep size.
pub(crate) async fn plan_and_store<D: DockerApi>(
    pool: &PgPool,
    docker: &D,
    policy: &Policy,
    opts: &PassOpts,
    run_id: i64,
) -> Result<Planned, WorkError> {
    let now = opts.now.unwrap_or_else(now_secs);
    let inv = Inventory::collect(docker).await?;
    let protected = Protected::from_containers(&inv.containers, &policy.protect);
    let p = plan(&inv, policy, now, &protected, opts.scope);
    let planned_bytes: u64 = p.items.iter().map(|i| i.bytes).sum();

    // the plan is stored first
    let mut tx = pool.begin().await?;
    let mut ids = Vec::with_capacity(p.items.len());
    for (n, it) in p.items.iter().enumerate() {
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO gc_items (run_id, ord, class, ref, bytes, reason, image_id, tags, keep_bytes)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) RETURNING id",
        )
        .bind(run_id)
        .bind(n as i32)
        .bind(it.class.as_str())
        .bind(&it.reference)
        .bind(it.bytes as i64)
        .bind(&it.reason)
        .bind(&it.image_id)
        .bind(json!(it.tags))
        .bind(it.keep_bytes as i64)
        .fetch_one(&mut *tx)
        .await?;
        ids.push(id);
    }
    sqlx::query("UPDATE gc_runs SET planned_count = $2, planned_bytes = $3, report = $4, status = 'planned', until_hours = $5 WHERE id = $1")
        .bind(run_id)
        .bind(p.items.len() as i32)
        .bind(planned_bytes as i64)
        .bind(serde_json::to_value(&p.report).unwrap_or_default())
        .bind(policy.cache_until_hours as i64)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    audit(
        pool,
        &opts.actor,
        "gc.planned",
        json!({"run": run_id, "items": p.items.len(), "bytes": planned_bytes, "scope": opts.scope.as_str(), "trigger": opts.trigger, "execute": opts.execute}),
    )
    .await;
    Ok(Planned {
        plan: p,
        ids,
        bytes: planned_bytes,
    })
}

/// What `execute_items` did.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Totals {
    pub deleted: usize,
    pub deleted_bytes: u64,
    pub skipped: usize,
    pub failed: usize,
    /// Stopped before the end (shutdown, or Docker stopped answering).
    pub interrupted: bool,
}

async fn work<D: DockerApi>(
    pool: &PgPool,
    docker: &D,
    policy: &Policy,
    opts: &PassOpts,
    stop: Option<&watch::Receiver<bool>>,
    run_id: i64,
) -> Result<PassResult, WorkError> {
    let planned = plan_and_store(pool, docker, policy, opts, run_id).await?;
    let p = &planned.plan;
    let mut res = PassResult {
        run_id,
        status: "planned".into(),
        planned: p.items.len(),
        planned_bytes: planned.bytes,
        deleted: 0,
        deleted_bytes: 0,
        skipped: 0,
        failed: 0,
    };
    if !opts.execute || p.items.is_empty() {
        if opts.execute {
            res.status = "done".into();
            sqlx::query("UPDATE gc_runs SET status = 'done' WHERE id = $1")
                .bind(run_id)
                .execute(pool)
                .await?;
        }
        return Ok(res);
    }

    let todo: Vec<(Item, i64)> = p
        .items
        .iter()
        .cloned()
        .zip(planned.ids.iter().copied())
        .collect();
    let t = execute_items(
        pool,
        docker,
        policy,
        &opts.actor,
        run_id,
        &todo,
        policy.cache_until_hours,
        opts.pause,
        stop,
        false,
    )
    .await?;
    res.deleted = t.deleted;
    res.deleted_bytes = t.deleted_bytes;
    res.skipped = t.skipped;
    res.failed = t.failed;
    res.status = if res.failed > 0 || t.interrupted {
        "partial"
    } else {
        "done"
    }
    .into();
    sqlx::query(
        "UPDATE gc_runs SET status = $2, deleted_count = $3, deleted_bytes = $4, skipped_count = $5, failed_count = $6 WHERE id = $1",
    )
    .bind(run_id)
    .bind(&res.status)
    .bind(res.deleted as i32)
    .bind(res.deleted_bytes as i64)
    .bind(res.skipped as i32)
    .bind(res.failed as i32)
    .execute(pool)
    .await?;
    Ok(res)
}

/// Delete the given items, one at a time. Immediately before each one the protection is checked again
/// against what containers hold now, and a protected item is skipped. A failure is recorded and the rest
/// goes on. `until_hours` is the age the build cache prune takes (stored with the plan, so an approved plan
/// prunes what was approved).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_items<D: DockerApi>(
    pool: &PgPool,
    docker: &D,
    policy: &Policy,
    actor: &str,
    run_id: i64,
    items: &[(Item, i64)],
    until_hours: u64,
    pause: Duration,
    stop: Option<&watch::Receiver<bool>>,
    gone_is_skipped: bool,
) -> Result<Totals, sqlx::Error> {
    let mut res = Totals::default();
    let mut unchecked_in_a_row = 0;
    for (it, id) in items {
        let id = *id;
        if stop.is_some_and(|s| *s.borrow()) {
            res.interrupted = true;
            break;
        }
        // re-check what protects it, right now
        let now_protected = match docker.containers().await {
            Ok(cs) => {
                unchecked_in_a_row = 0;
                Ok(Protected::from_containers(&cs, &policy.protect))
            }
            Err(e) => Err(e),
        };
        let skip_reason = match &now_protected {
            Ok(prot) => protection(prot, it),
            Err(e) => {
                unchecked_in_a_row += 1;
                Some(format!("could not check what uses it: {e}"))
            }
        };
        if let Some(reason) = skip_reason {
            res.skipped += 1;
            sqlx::query("UPDATE gc_items SET status = 'skipped', error = $2, finished_at = now() WHERE id = $1")
                .bind(id)
                .bind(&reason)
                .execute(pool)
                .await?;
            audit(
                pool,
                actor,
                "gc.skipped",
                json!({"run": run_id, "class": it.class.as_str(), "ref": it.reference, "why": reason}),
            )
            .await;
            if unchecked_in_a_row >= 3 {
                // Docker does not answer; stop instead of skipping the rest one by one
                res.interrupted = true;
                break;
            }
            continue;
        }
        let outcome: Result<u64, DockerError> = match it.class {
            Class::Image => docker.remove_image(&it.reference).await.map(|_| it.bytes),
            Class::Volume => docker.remove_volume(&it.reference).await.map(|_| it.bytes),
            Class::BuildCache => docker.prune_build_cache(until_hours, it.keep_bytes).await,
        };
        match outcome {
            Ok(freed) => {
                res.deleted += 1;
                res.deleted_bytes += freed;
                sqlx::query("UPDATE gc_items SET status = 'deleted', freed = $2, error = NULL, finished_at = now() WHERE id = $1")
                    .bind(id)
                    .bind(freed as i64)
                    .execute(pool)
                    .await?;
                audit(
                    pool,
                    actor,
                    "gc.deleted",
                    json!({"run": run_id, "class": it.class.as_str(), "ref": it.reference, "bytes": freed}),
                )
                .await;
            }
            // an approved plan can wait for days: what Docker no longer has is not a failure
            Err(e) if gone_is_skipped && is_gone(&e.0) => {
                res.skipped += 1;
                sqlx::query("UPDATE gc_items SET status = 'skipped', error = 'already gone', finished_at = now() WHERE id = $1")
                    .bind(id)
                    .execute(pool)
                    .await?;
            }
            Err(e) => {
                res.failed += 1;
                let msg: String = e.0.chars().take(500).collect();
                sqlx::query("UPDATE gc_items SET status = 'failed', error = $2, finished_at = now() WHERE id = $1")
                    .bind(id)
                    .bind(&msg)
                    .execute(pool)
                    .await?;
            }
        }
        if !pause.is_zero() {
            tokio::time::sleep(pause).await;
        }
    }
    Ok(res)
}

/// Docker's answer for something that is not there any more.
fn is_gone(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    m.contains("no such image") || m.contains("no such volume")
}

/// Why an item must not be deleted right now, if it must not.
pub(crate) fn protection(prot: &Protected, it: &Item) -> Option<String> {
    match it.class {
        Class::Image => prot.image(&it.image_id, &it.tags),
        Class::Volume => prot.volume(&it.reference),
        Class::BuildCache => None,
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum WorkError {
    #[error(transparent)]
    Db(#[from] sqlx::Error),
    #[error("docker: {0}")]
    Docker(#[from] DockerError),
}
