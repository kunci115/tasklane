//! A cleanup that needs a person starts as an issue (docs/design/08-restart-and-disk.md, part D).
//!
//! With `TASKLANE_OPS_REPO` set, a pass that finds something to delete does not delete by itself:
//! 1. it stores the plan and its hash, opens an issue in the operations repository and makes the ticket for it;
//! 2. the level (see `level.rs`) says who must approve: L1 nothing (the issue is a record and the pass goes on),
//!    L2 a team approver, L3 the owner. The approval is the ordinary one, bound to the plan hash;
//! 3. an approved ticket gets a `gc` job. The job recomputes the hash from the stored items, refuses if it differs
//!    from the approved one, deletes only those items (protection checked again before each), comments the
//!    result on the issue and closes it. A failure fails the ticket, so it shows under Needs you.
//!
//! At the critical watermark the rebuildable items (images, build cache) may run without waiting; the issue says so.
//! Nothing above L1 ever runs unapproved.

use serde_json::{json, Value};
use sqlx::Row;
use tasklane_core::{Actor, Level, State};
use tasklane_queue::ClaimedJob;
use tokio::sync::watch;

use super::disk::free_bytes;
use super::executor::{
    execute_items, now_secs, plan_and_store, GcError, PassOpts, PassOutcome, PassResult, LOCK_KEY,
};
use super::level::{date_of, gb, level_for, outside_policy, plan_hash, rebuildable, Line};
use super::planner::{Class, Item, Report};
use super::GcMode;
use crate::steward::plan::PlanIn;
use crate::{Error, Orchestrator, RunResult, MARKER};

/// What a person is shown of one item.
const LARGEST: usize = 10;

fn parse_class(s: &str) -> Option<Class> {
    [Class::Image, Class::BuildCache, Class::Volume]
        .into_iter()
        .find(|c| c.as_str() == s)
}

/// A stored item with its row id and where it stands.
#[derive(Debug, Clone)]
pub(crate) struct Stored {
    pub id: i64,
    pub status: String,
    pub item: Item,
}

/// The columns of `gc_runs` the approval flow works with.
#[derive(Debug, Clone)]
pub(crate) struct GcRun {
    pub id: i64,
    pub status: String,
    pub plan_hash: Option<String>,
    pub until_hours: u64,
    pub issue_repo: Option<String>,
    pub issue_ref: Option<String>,
    pub reported: bool,
    pub issue_closed: bool,
    pub emergency: bool,
    pub free_before: Option<u64>,
    pub free_after: Option<u64>,
    pub deleted: i64,
    pub deleted_bytes: u64,
    pub skipped: i64,
    pub failed: i64,
    pub error: Option<String>,
}

/// What a finished execution came to.
#[derive(Debug, Clone)]
pub(crate) struct Summary {
    /// Every item was dealt with and none failed.
    pub ok: bool,
    pub reason: String,
}

// ---- the text a person reads -----------------------------------------------------------------------------

pub(crate) fn issue_title(now: i64, items: usize, bytes: u64) -> String {
    format!(
        "Disk cleanup {}: {items} item{}, {}",
        date_of(now),
        if items == 1 { "" } else { "s" },
        gb(bytes)
    )
}

pub(crate) struct BodyIn<'a> {
    pub free_before: Option<u64>,
    pub state: &'a str,
    pub items: &'a [Item],
    pub report: &'a Report,
    pub level: Level,
    pub why: &'a [String],
    pub hash: &'a str,
    pub budget: u64,
    pub keep_tags: usize,
    pub min_age_days: u64,
    /// The rebuildable items run at once because the disk is critical.
    pub emergency: bool,
}

pub(crate) fn issue_body(i: &BodyIn) -> String {
    let lvl = u8::from(i.level);
    let total: u64 = i.items.iter().map(|x| x.bytes).sum();
    let mut b = String::new();
    b.push_str("A disk cleanup plan from tasklane. ");
    match (i.level, i.emergency) {
        (Level::L1, _) => b.push_str(&format!(
            "**Level 1**: rebuildable items (and the leftover volumes, when they are switched on) only and within the {} that may run without a person, so it runs now and this issue is the record.\n\n",
            gb(i.budget)
        )),
        (_, true) => b.push_str(&format!(
            "**Level {lvl}**, but the disk is critical: the rebuildable items (images, build cache) run now without waiting. Anything else waits for approval.\n\n"
        )),
        (_, false) => b.push_str(&format!(
            "**Level {lvl}**: nothing is deleted until {} approves this exact plan on its ticket in the tasklane console. A plan that changes gets a new hash and needs a new approval.\n\n",
            if i.level == Level::L2 { "a team approver" } else { "the owner" }
        )),
    }
    if !i.why.is_empty() {
        b.push_str("Why this level:\n");
        for w in i.why {
            b.push_str(&format!("- {w}\n"));
        }
        b.push('\n');
    }
    b.push_str(&format!(
        "Free space before: {} (disk state: {}).\nPlan: {} item(s), up to {}.\n\n",
        i.free_before.map(gb).unwrap_or_else(|| "unknown".into()),
        i.state,
        i.items.len(),
        gb(total)
    ));
    b.push_str("| Class | Items | Up to |\n|---|---|---|\n");
    for (name, class) in [
        ("Images", Class::Image),
        ("Build cache", Class::BuildCache),
        ("Volumes", Class::Volume),
    ] {
        let (n, bytes) = i
            .items
            .iter()
            .filter(|x| x.class == class)
            .fold((0u64, 0u64), |(n, b), x| (n + 1, b + x.bytes));
        b.push_str(&format!("| {name} | {n} | {} |\n", gb(bytes)));
    }
    b.push_str(&format!("\nThe {LARGEST} largest items:\n"));
    let mut big: Vec<&Item> = i.items.iter().collect();
    big.sort_by_key(|a| std::cmp::Reverse(a.bytes));
    for (n, it) in big.iter().take(LARGEST).enumerate() {
        b.push_str(&format!(
            "{}. {} `{}`, up to {}: {}\n",
            n + 1,
            it.class.as_str().replace('_', " "),
            it.reference.chars().take(90).collect::<String>(),
            gb(it.bytes),
            it.reason
        ));
    }
    let r = i.report;
    b.push_str("\nKept, and why:\n");
    b.push_str(&format!(
        "- Images: {} in use by a container, {} protected by name, {} younger than {} days or among the newest {} tags of their repository.\n",
        r.images_in_use.count,
        r.images_protected.count,
        r.images_young.count + r.images_newest.count,
        i.min_age_days,
        i.keep_tags
    ));
    b.push_str(&format!(
        "- Volumes: {} in use, {} protected, {} too young. Never deleted by the cleaner, only reported: {}.\n",
        r.volumes_in_use.count,
        r.volumes_protected.count,
        r.volumes_young.count,
        if r.volumes_report_only.is_empty() {
            "none".to_string()
        } else {
            r.volumes_report_only
                .iter()
                .take(5)
                .map(|(n, bytes, _)| format!("`{n}` ({})", gb(*bytes)))
                .collect::<Vec<_>>()
                .join(", ")
        }
    ));
    b.push_str(&format!("\nPlan hash: `{}`\n\n{MARKER}", i.hash));
    b
}

fn result_text(run: &GcRun, failures: &[(String, String)]) -> String {
    let mut t = String::new();
    match run.status.as_str() {
        "done" | "partial" | "failed" | "executing" => {
            t.push_str(if run.status == "done" {
                "Disk cleanup finished.\n\n"
            } else {
                "Disk cleanup stopped before the end. A person has to look at it.\n\n"
            });
            t.push_str(&format!(
                "- Deleted: {} item(s), {}\n- Skipped: {} (became protected, already gone, or could not be checked)\n- Failed: {}\n- Free space: {} before, {} after\n",
                run.deleted,
                gb(run.deleted_bytes),
                run.skipped,
                run.failed,
                run.free_before.map(gb).unwrap_or_else(|| "unknown".into()),
                run.free_after.map(gb).unwrap_or_else(|| "unknown".into()),
            ));
            if run.emergency {
                t.push_str("\nThe disk was critical when this plan was made, so the rebuildable items (images, build cache) ran without waiting for approval. Nothing else did.\n");
            }
            if !failures.is_empty() {
                t.push_str("\nSkipped or failed items:\n");
                for (r, why) in failures.iter().take(10) {
                    t.push_str(&format!("- `{r}`: {why}\n"));
                }
            }
        }
        "superseded" => t.push_str(&format!(
            "This plan was replaced by a newer one ({}). Nothing in it was deleted by this ticket.\n",
            run.error.as_deref().unwrap_or("see the newer cleanup issue")
        )),
        "rejected" => t.push_str("Rejected, or the issue was closed without approval. Nothing was deleted.\n"),
        "expired" => t.push_str("Nobody decided in time. Nothing was deleted.\n"),
        other => t.push_str(&format!("This cleanup ended as {other}. Nothing more will run.\n")),
    }
    t.push_str(&format!("\n{MARKER}"));
    t
}

// ---- storage ---------------------------------------------------------------------------------------------

fn u(v: i64) -> u64 {
    v.max(0) as u64
}

impl Orchestrator {
    /// Take the cleaner's lock on a connection of its own (the same lock `run_pass` takes). `None`: held elsewhere.
    async fn gc_try_lock(&self) -> Result<Option<sqlx::PgConnection>, sqlx::Error> {
        let mut conn = self.pool.acquire().await?.detach();
        let got: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
            .bind(LOCK_KEY)
            .fetch_one(&mut conn)
            .await?;
        Ok(got.then_some(conn))
    }

    async fn gc_unlock(mut conn: sqlx::PgConnection) {
        let _ = sqlx::query("SELECT pg_advisory_unlock($1)")
            .bind(LOCK_KEY)
            .execute(&mut conn)
            .await;
    }

    pub(crate) async fn gc_run_row(&self, run_id: i64) -> Result<Option<GcRun>, sqlx::Error> {
        let r = sqlx::query(
            "SELECT id, status, plan_hash, until_hours, issue_repo, issue_ref, reported, issue_closed,
                    emergency, free_before, free_after, deleted_count::bigint AS deleted,
                    deleted_bytes, skipped_count::bigint AS skipped, failed_count::bigint AS failed, error
             FROM gc_runs WHERE id = $1",
        )
        .bind(run_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(r.map(|r| GcRun {
            id: r.get("id"),
            status: r.get("status"),
            plan_hash: r.get("plan_hash"),
            until_hours: u(r.get("until_hours")),
            issue_repo: r.get("issue_repo"),
            issue_ref: r.get("issue_ref"),
            reported: r.get("reported"),
            issue_closed: r.get("issue_closed"),
            emergency: r.get("emergency"),
            free_before: r.get::<Option<i64>, _>("free_before").map(u),
            free_after: r.get::<Option<i64>, _>("free_after").map(u),
            deleted: r.get("deleted"),
            deleted_bytes: u(r.get("deleted_bytes")),
            skipped: r.get("skipped"),
            failed: r.get("failed"),
            error: r.get("error"),
        }))
    }

    /// The run the ticket was made for.
    async fn gc_run_of_ticket(&self, ticket_id: i64) -> Result<Option<GcRun>, sqlx::Error> {
        let id: Option<i64> = sqlx::query_scalar(
            "SELECT id FROM gc_runs WHERE ticket_id = $1 ORDER BY id DESC LIMIT 1",
        )
        .bind(ticket_id)
        .fetch_optional(&self.pool)
        .await?;
        match id {
            Some(id) => self.gc_run_row(id).await,
            None => Ok(None),
        }
    }

    /// The items of a run as stored, in plan order.
    pub(crate) async fn gc_stored_items(&self, run_id: i64) -> Result<Vec<Stored>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT id, class, ref, bytes, reason, image_id, tags, keep_bytes, status FROM gc_items WHERE run_id = $1 ORDER BY ord",
        )
        .bind(run_id)
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let class: String = r.get("class");
            let Some(class) = parse_class(&class) else {
                return Err(sqlx::Error::Protocol(format!(
                    "stored item of unknown class {class:?}"
                )));
            };
            let tags: Value = r.get("tags");
            out.push(Stored {
                id: r.get("id"),
                status: r.get("status"),
                item: Item {
                    class,
                    reference: r.get("ref"),
                    image_id: r.get("image_id"),
                    tags: tags
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(|t| t.as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default(),
                    bytes: u(r.get("bytes")),
                    reason: r.get("reason"),
                    created: 0,
                    keep_bytes: u(r.get("keep_bytes")),
                },
            });
        }
        Ok(out)
    }

    pub(crate) async fn gc_audit(&self, action: &str, ticket_id: i64, detail: Value) {
        let _ = sqlx::query(
            "INSERT INTO audit_events (actor, action, ticket_id, detail) VALUES ('gc', $1, $2, $3)",
        )
        .bind(action)
        .bind(ticket_id)
        .bind(detail)
        .execute(&self.pool)
        .await;
    }

    /// The operations repository as a service this install may open issues in. `Err` says why not.
    pub(crate) async fn gc_ops_service(&self, repo: &str) -> Result<i64, String> {
        let db = |e: sqlx::Error| e.to_string();
        let (service_id, mode, archived): (i64, String, bool) = sqlx::query_as(
            "SELECT id, CASE WHEN overrides->>'mode_cap' = 'watch' THEN 'watch' ELSE mode END, archived
             FROM services WHERE source = $1 AND external_id = $2",
        )
        .bind(&self.cfg.source_name)
        .bind(repo)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?
        .ok_or_else(|| format!("TASKLANE_OPS_REPO {repo} is not a repository this install knows"))?;
        if archived || mode == "watch" {
            return Err(format!(
                "the operations repository {repo} is archived or in watch mode, so no issue can be opened or worked on"
            ));
        }
        if let crate::Owner::Foreign(who) = self
            .ensure_owner(service_id, repo)
            .await
            .map_err(|e| e.to_string())?
        {
            return Err(format!(
                "the operations repository {repo} is handled by {who}"
            ));
        }
        Ok(service_id)
    }

    // ---- the pass --------------------------------------------------------------------------------------------

    /// One pass when the operations repository is set and the cleaner may delete: plan, open the issue,
    /// and run only what the level allows without a person.
    pub(crate) async fn gc_pass_ops(
        &self,
        opts: PassOpts,
        stop: Option<&watch::Receiver<bool>>,
    ) -> Result<PassOutcome, GcError> {
        let Some(conn) = self.gc_try_lock().await? else {
            return Ok(PassOutcome::Busy);
        };
        let out = self.gc_pass_locked(&opts, stop).await;
        Self::gc_unlock(conn).await;
        out.map(PassOutcome::Ran).map_err(GcError::Db)
    }

    async fn gc_pass_locked(
        &self,
        opts: &PassOpts,
        stop: Option<&watch::Receiver<bool>>,
    ) -> Result<PassResult, sqlx::Error> {
        let pool = &self.pool;
        self.gc_recover_dead().await;
        self.gc_settle_ended().await;
        // An approved plan waits for its job or is running: do not plan on top of it.
        let busy: Option<i64> = sqlx::query_scalar(
            "SELECT r.id FROM gc_runs r JOIN tickets t ON t.id = r.ticket_id
             WHERE r.status IN ('approved', 'executing') AND t.state = 'queued' ORDER BY r.id DESC LIMIT 1",
        )
        .fetch_optional(pool)
        .await?;
        if let Some(id) = busy {
            return self.gc_result(id, "waiting").await;
        }
        let free_before = free_bytes(&opts.df_path).await;
        let run_id: i64 = sqlx::query_scalar(
            "INSERT INTO gc_runs (mode, scope, trigger, actor, state, executed, free_before)
             VALUES ($1, $2, $3, $4, $5, true, $6) RETURNING id",
        )
        .bind(&opts.mode)
        .bind(opts.scope.as_str())
        .bind(&opts.trigger)
        .bind(&opts.actor)
        .bind(&opts.state)
        .bind(free_before.map(|v| v as i64))
        .fetch_one(pool)
        .await?;
        let r = self.gc_pass_run(opts, stop, run_id, free_before).await;
        let free_after = free_bytes(&opts.df_path).await;
        match r {
            Ok(res) => {
                sqlx::query(
                    "UPDATE gc_runs SET finished_at = coalesce(finished_at, now()), free_after = coalesce(free_after, $2) WHERE id = $1",
                )
                .bind(run_id)
                .bind(free_after.map(|v| v as i64))
                .execute(pool)
                .await?;
                Ok(res)
            }
            Err(msg) => {
                // nothing was deleted by this pass; the next tick tries again
                let msg: String = msg.chars().take(500).collect();
                sqlx::query(
                    "UPDATE gc_runs SET finished_at = now(), free_after = $2, status = 'failed', error = $3 WHERE id = $1",
                )
                .bind(run_id)
                .bind(free_after.map(|v| v as i64))
                .bind(&msg)
                .execute(pool)
                .await?;
                self.gc_result(run_id, "failed").await
            }
        }
    }

    /// The result of a run as the daemon's loop reports it.
    async fn gc_result(&self, run_id: i64, status: &str) -> Result<PassResult, sqlx::Error> {
        let (planned, bytes, deleted, deleted_bytes, skipped, failed): (i64, i64, i64, i64, i64, i64) =
            sqlx::query_as(
                "SELECT planned_count::bigint, planned_bytes, deleted_count::bigint, deleted_bytes, skipped_count::bigint, failed_count::bigint
                 FROM gc_runs WHERE id = $1",
            )
            .bind(run_id)
            .fetch_one(&self.pool)
            .await?;
        Ok(PassResult {
            run_id,
            status: status.into(),
            planned: planned as usize,
            planned_bytes: u(bytes),
            deleted: deleted as usize,
            deleted_bytes: u(deleted_bytes),
            skipped: skipped as usize,
            failed: failed as usize,
        })
    }

    /// Everything after the run row exists. `Err` is the reason the pass failed; nothing was deleted then.
    async fn gc_pass_run(
        &self,
        opts: &PassOpts,
        stop: Option<&watch::Receiver<bool>>,
        run_id: i64,
        free_before: Option<u64>,
    ) -> Result<PassResult, String> {
        let (pool, gc) = (&self.pool, &self.cfg.gc);
        let db = |e: sqlx::Error| e.to_string();
        let repo = gc.ops_repo.clone().ok_or("TASKLANE_OPS_REPO is not set")?;
        let planned = plan_and_store(pool, &gc.docker, &gc.policy, opts, run_id)
            .await
            .map_err(|e| e.to_string())?;
        let items = &planned.plan.items;
        if items.is_empty() {
            sqlx::query("UPDATE gc_runs SET status = 'done' WHERE id = $1")
                .bind(run_id)
                .execute(pool)
                .await
                .map_err(db)?;
            return self.gc_result(run_id, "done").await.map_err(db);
        }
        let now = opts.now.unwrap_or_else(now_secs);
        let until = gc.policy.cache_until_hours;
        let hash = plan_hash(until, items);
        let lines: Vec<Line> = items.iter().map(Line::of).collect();
        let (level, mut why) = level_for(&lines, gc.auto_bytes, &gc.policy);

        // Critical disk: the rebuildable items may go without waiting. Nothing else does.
        let critical = opts.state == "critical";
        let emergency_ok = |i: &Item| {
            rebuildable(i.class.as_str()) && outside_policy(&Line::of(i), &gc.policy).is_none()
        };
        let all_rebuildable = items.iter().all(emergency_ok);
        let auto_all = level == Level::L1 || (critical && all_rebuildable);
        let emergency = critical && level > Level::L1 && items.iter().any(emergency_ok);
        if emergency {
            why.push("the disk is critical: the rebuildable items run without waiting".into());
        }
        sqlx::query("UPDATE gc_runs SET plan_hash = $2, level = $3, emergency = $4 WHERE id = $1")
            .bind(run_id)
            .bind(&hash)
            .bind(i16::from(u8::from(level)))
            .bind(emergency)
            .execute(pool)
            .await
            .map_err(db)?;

        // The same plan is already waiting: keep that issue, do not open another.
        if !auto_all {
            let same: Option<i64> = sqlx::query_scalar(
                "SELECT r.id FROM gc_runs r JOIN tickets t ON t.id = r.ticket_id
                 WHERE r.status = 'awaiting' AND t.state = 'awaiting_approval' AND r.plan_hash = $1 AND r.id <> $2
                 ORDER BY r.id DESC LIMIT 1",
            )
            .bind(&hash)
            .bind(run_id)
            .fetch_optional(pool)
            .await
            .map_err(db)?;
            if let Some(old) = same {
                sqlx::query("DELETE FROM gc_runs WHERE id = $1")
                    .bind(run_id)
                    .execute(pool)
                    .await
                    .map_err(db)?;
                return self.gc_result(old, "awaiting").await.map_err(db);
            }
        }

        // the issue
        let service_id = self.gc_ops_service(&repo).await?;
        let title = issue_title(now, items.len(), planned.bytes);
        let body = issue_body(&BodyIn {
            free_before,
            state: &opts.state,
            items,
            report: &planned.plan.report,
            level,
            why: &why,
            hash: &hash,
            budget: gc.auto_bytes,
            keep_tags: gc.policy.keep_tags,
            min_age_days: gc.policy.min_age_days,
            emergency,
        });
        let made = self
            .source
            .call(
                "create_item",
                json!({"service": repo, "title": title, "body": body, "labels": []}),
                self.cfg.call_timeout,
            )
            .await
            .map_err(|e| format!("could not open the cleanup issue in {repo}: {e}"))?;
        let issue_ref = made
            .get("ref")
            .and_then(Value::as_str)
            .filter(|r| !r.is_empty())
            .ok_or("the source answered create_item without a ref")?
            .to_string();

        // the ticket (the sync may have seen the new issue first: then its bare ticket is taken over)
        let mut tx = pool.begin().await.map_err(db)?;
        let ticket_id: Option<i64> = sqlx::query_scalar(
            "INSERT INTO tickets (service_id, external_ref, title, state, level, level_reasons, plan_hash, plan_text, duplicate_checked)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, true)
             ON CONFLICT (service_id, external_ref) DO UPDATE SET title = EXCLUDED.title, state = EXCLUDED.state,
               level = EXCLUDED.level, level_reasons = EXCLUDED.level_reasons, plan_hash = EXCLUDED.plan_hash,
               plan_text = EXCLUDED.plan_text, duplicate_checked = true, updated_at = now()
             WHERE tickets.state = 'new'
             RETURNING id",
        )
        .bind(service_id)
        .bind(&issue_ref)
        .bind(&title)
        .bind(if auto_all { "queued" } else { "awaiting_approval" })
        .bind(i16::from(u8::from(level)))
        .bind(json!(why))
        .bind(&hash)
        .bind(crate::steps::develop::cap(&body))
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let Some(ticket_id) = ticket_id else {
            return Err(format!(
                "issue {repo}#{issue_ref} was opened, but it already is a ticket in another state"
            ));
        };
        sqlx::query("UPDATE jobs SET status = 'done' WHERE ticket_id = $1 AND kind = 'triage' AND status = 'queued'")
            .bind(ticket_id)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        // a plan that needs a person is read by the steward before anyone is asked: until it has, the
        // approval stays out of the console's Needs-you list and the chat announcement (`steward::pending_sql`)
        let review = !auto_all && self.steward_on();
        sqlx::query(
            "UPDATE gc_runs SET ticket_id = $2, issue_repo = $3, issue_ref = $4, status = $5,
                    steward_status = CASE WHEN $6 THEN 'pending' END, steward_at = CASE WHEN $6 THEN now() END
             WHERE id = $1",
        )
        .bind(run_id)
        .bind(ticket_id)
        .bind(&repo)
        .bind(&issue_ref)
        .bind(if auto_all { "executing" } else { "awaiting" })
        .bind(review)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        sqlx::query("INSERT INTO audit_events (actor, action, ticket_id, detail) VALUES ('gc', 'gc.issue_opened', $1, $2)")
            .bind(ticket_id)
            .bind(json!({"run": run_id, "repo": repo, "issue": issue_ref, "level": u8::from(level), "plan_hash": hash,
                         "items": items.len(), "bytes": planned.bytes, "runs_now": auto_all, "emergency": emergency}))
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        tx.commit().await.map_err(db)?;

        let todo: Vec<(Item, i64)> = items
            .iter()
            .cloned()
            .zip(planned.ids.iter().copied())
            .collect();
        if auto_all {
            return self
                .gc_run_without_waiting(run_id, ticket_id, &todo, until, stop)
                .await;
        }
        // a newer plan replaces one that still waits: one open cleanup issue at a time
        self.gc_supersede_others(run_id, &repo, &issue_ref).await;
        if emergency {
            let now_ok: Vec<(Item, i64)> =
                todo.into_iter().filter(|(i, _)| emergency_ok(i)).collect();
            let t = execute_items(
                pool, &gc.docker, &gc.policy, "gc", run_id, &now_ok, until, gc.pause, stop, true,
            )
            .await
            .map_err(db)?;
            let s = self.gc_recount(run_id, false).await.map_err(db)?;
            self.gc_audit(
                "gc.executed",
                ticket_id,
                json!({"run": run_id, "emergency": true, "deleted": t.deleted, "skipped": t.skipped, "failed": t.failed, "bytes": t.deleted_bytes, "still_waiting": items.len() - now_ok.len()}),
            )
            .await;
            let text = format!(
                "The disk is critical ({} free), so the rebuildable items of this plan (images, build cache) ran now without waiting: {} deleted ({}), {} skipped, {} failed. {} item(s) wait for approval.\n\n{MARKER}",
                free_before.map(gb).unwrap_or_else(|| "unknown".into()),
                s.deleted, gb(s.deleted_bytes), s.skipped, s.failed, items.len() - now_ok.len()
            );
            if let Err(e) = self.gc_comment(&repo, &issue_ref, &text).await {
                eprintln!("gc: {e}");
            }
        }
        if review {
            // never fails the pass; a failure or a timeout says so on the issue and the approval goes on
            self.steward_review_plan(&PlanIn {
                run_id,
                ticket_id,
                repo: &repo,
                issue: &issue_ref,
                title: &title,
                items,
                report: &planned.plan.report,
                level,
                why: &why,
                free_before,
                state: &opts.state,
            })
            .await;
        }
        self.gc_result(run_id, "awaiting").await.map_err(db)
    }

    /// Level 1 (or critical with rebuildable items only): the issue exists, so run the plan now.
    async fn gc_run_without_waiting(
        &self,
        run_id: i64,
        ticket_id: i64,
        todo: &[(Item, i64)],
        until: u64,
        stop: Option<&watch::Receiver<bool>>,
    ) -> Result<PassResult, String> {
        let (pool, gc) = (&self.pool, &self.cfg.gc);
        let db = |e: sqlx::Error| e.to_string();
        let t = execute_items(
            pool, &gc.docker, &gc.policy, "gc", run_id, todo, until, gc.pause, stop, true,
        )
        .await
        .map_err(db)?;
        let s = self
            .gc_conclude(run_id, ticket_id, t.interrupted)
            .await
            .map_err(db)?;
        let ended = if s.ok {
            self.gc_end_ticket(ticket_id, State::ClosedDone, None).await
        } else {
            self.gc_end_ticket(ticket_id, State::Failed, Some(&s.reason))
                .await
        };
        if let Err(e) = ended {
            eprintln!("gc: ticket {ticket_id}: {e}");
        }
        if s.ok {
            self.gc_report_and_close(run_id, true).await;
        }
        self.gc_result(run_id, if s.ok { "done" } else { "partial" })
            .await
            .map_err(db)
    }

    /// Count what happened to a run's items from the database, store it on the run and say how it ended.
    async fn gc_recount(&self, run_id: i64, finished: bool) -> Result<GcRun, sqlx::Error> {
        sqlx::query(
            "UPDATE gc_runs r SET deleted_count = c.deleted, deleted_bytes = c.bytes, skipped_count = c.skipped, failed_count = c.failed
             FROM (SELECT count(*) FILTER (WHERE status = 'deleted')::int AS deleted,
                          coalesce(sum(freed) FILTER (WHERE status = 'deleted'), 0)::bigint AS bytes,
                          count(*) FILTER (WHERE status = 'skipped')::int AS skipped,
                          count(*) FILTER (WHERE status = 'failed')::int AS failed
                   FROM gc_items WHERE run_id = $1) c
             WHERE r.id = $1",
        )
        .bind(run_id)
        .execute(&self.pool)
        .await?;
        if finished {
            let free_after = free_bytes(&self.gc_df_path()).await;
            sqlx::query("UPDATE gc_runs SET finished_at = now(), free_after = $2 WHERE id = $1")
                .bind(run_id)
                .bind(free_after.map(|v| v as i64))
                .execute(&self.pool)
                .await?;
        }
        Ok(self.gc_run_row(run_id).await?.expect("the run exists"))
    }

    /// After an execution: counts, status, the `gc.executed` audit event and, when something is left undone,
    /// the result on the issue. The caller ends the ticket.
    async fn gc_conclude(
        &self,
        run_id: i64,
        ticket_id: i64,
        interrupted: bool,
    ) -> Result<Summary, sqlx::Error> {
        let run = self.gc_recount(run_id, true).await?;
        let left: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM gc_items WHERE run_id = $1 AND status = 'planned'",
        )
        .bind(run_id)
        .fetch_one(&self.pool)
        .await?;
        let ok = run.failed == 0 && left == 0 && !interrupted;
        sqlx::query("UPDATE gc_runs SET status = $2 WHERE id = $1")
            .bind(run_id)
            .bind(if ok { "done" } else { "partial" })
            .execute(&self.pool)
            .await?;
        self.gc_audit(
            "gc.executed",
            ticket_id,
            json!({"run": run_id, "deleted": run.deleted, "skipped": run.skipped, "failed": run.failed,
                   "not_run": left, "bytes": run.deleted_bytes, "free_before": run.free_before, "free_after": run.free_after,
                   "emergency": run.emergency, "ok": ok}),
        )
        .await;
        let reason = format!(
            "{} item(s) failed and {left} did not run; {} deleted, {} skipped. The issue and the Disk card list them.",
            run.failed, run.deleted, run.skipped
        );
        if !ok {
            self.gc_report_and_close(run_id, false).await;
        }
        Ok(Summary { ok, reason })
    }

    /// Move the ticket out of `queued`: done, or failed with the reason.
    async fn gc_end_ticket(
        &self,
        ticket_id: i64,
        to: State,
        reason: Option<&str>,
    ) -> Result<(), Error> {
        let mut tx = self.pool.begin().await?;
        self.set_state(&mut tx, ticket_id, State::Queued, to, Actor::Orchestrator)
            .await?;
        if let Some(r) = reason {
            sqlx::query("UPDATE tickets SET last_error = $2 WHERE id = $1")
                .bind(ticket_id)
                .bind(r)
                .execute(&mut *tx)
                .await?;
        }
        self.audit(
            &mut tx,
            ticket_id,
            if to == State::Failed {
                "ticket.failed"
            } else {
                "ticket.closed_done"
            },
            json!({"from": "queued", "job": "gc", "reason": reason}),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    // ---- the issue ------------------------------------------------------------------------------------------

    pub(crate) async fn gc_comment(
        &self,
        repo: &str,
        issue: &str,
        text: &str,
    ) -> Result<(), String> {
        self.source
            .call(
                "comment",
                json!({"service": repo, "ref": issue, "body": text}),
                self.cfg.call_timeout,
            )
            .await
            .map(|_| ())
            .map_err(|e| format!("could not comment on {repo}#{issue}: {e}"))
    }

    /// Put the result (or the reason it ended) on the issue once, and close the issue once. A step that
    /// fails is left for the next tick (`gc_settle_ended`).
    pub(crate) async fn gc_report_and_close(&self, run_id: i64, close: bool) {
        let Ok(Some(run)) = self.gc_run_row(run_id).await else {
            return;
        };
        let (Some(repo), Some(issue)) = (run.issue_repo.clone(), run.issue_ref.clone()) else {
            return;
        };
        if !run.reported {
            let failures: Vec<(String, String)> = sqlx::query(
                "SELECT ref, coalesce(error, status) AS why FROM gc_items
                 WHERE run_id = $1 AND status IN ('failed', 'skipped') ORDER BY ord",
            )
            .bind(run_id)
            .fetch_all(&self.pool)
            .await
            .unwrap_or_default()
            .iter()
            .map(|r| (r.get("ref"), r.get("why")))
            .collect();
            if let Err(e) = self
                .gc_comment(&repo, &issue, &result_text(&run, &failures))
                .await
            {
                eprintln!("gc: {e}");
                return;
            }
            let _ = sqlx::query("UPDATE gc_runs SET reported = true WHERE id = $1")
                .bind(run_id)
                .execute(&self.pool)
                .await;
        }
        if close && !run.issue_closed {
            match self
                .source
                .call(
                    "close_item",
                    json!({"service": repo, "ref": issue}),
                    self.cfg.call_timeout,
                )
                .await
            {
                Ok(_) => {
                    let _ = sqlx::query("UPDATE gc_runs SET issue_closed = true WHERE id = $1")
                        .bind(run_id)
                        .execute(&self.pool)
                        .await;
                }
                Err(e) => eprintln!("gc: could not close {repo}#{issue}: {e}"),
            }
        }
    }

    /// Plans that ended without a result on their issue (rejected, expired, superseded, or a step that failed
    /// earlier): say so on the issue and close it. A few at a time, only recent ones.
    pub(crate) async fn gc_settle_ended(&self) {
        let rows: Vec<(i64, String, String)> = sqlx::query_as(
            "SELECT r.id, r.status, t.state FROM gc_runs r JOIN tickets t ON t.id = r.ticket_id
             WHERE r.issue_ref IS NOT NULL AND (NOT r.reported OR NOT r.issue_closed)
               AND t.state IN ('closed_done', 'closed_rejected', 'closed_stale', 'closed_duplicate')
               AND r.started_at > now() - interval '7 days'
             ORDER BY r.id LIMIT 10",
        )
        .fetch_all(&self.pool)
        .await
        .unwrap_or_default();
        for (id, status, state) in rows {
            if matches!(status.as_str(), "awaiting" | "approved") {
                let to = if state == "closed_stale" {
                    "expired"
                } else {
                    "rejected"
                };
                let _ = sqlx::query("UPDATE gc_runs SET status = $2, finished_at = coalesce(finished_at, now()) WHERE id = $1")
                    .bind(id)
                    .bind(to)
                    .execute(&self.pool)
                    .await;
            }
            self.gc_report_and_close(id, true).await;
        }
    }

    /// Like `gc_settle_ended`, for the loop: only when this daemon can take the cleaner's lock.
    pub async fn gc_settle_issues(&self) {
        if let Ok(Some(conn)) = self.gc_try_lock().await {
            self.gc_recover_dead().await;
            self.gc_settle_ended().await;
            Self::gc_unlock(conn).await;
        }
    }

    /// A plan that was running when the daemon stopped (its ticket is `queued` and no job holds it): the run
    /// fails and so does the ticket, so a person sees it. "Try again" runs what is left of the stored plan.
    async fn gc_recover_dead(&self) {
        let rows: Vec<(i64, i64)> = sqlx::query_as(
            "SELECT r.id, r.ticket_id FROM gc_runs r JOIN tickets t ON t.id = r.ticket_id
             WHERE r.status = 'executing' AND t.state = 'queued'
               AND NOT EXISTS (SELECT 1 FROM jobs j WHERE j.ticket_id = t.id AND j.status IN ('queued', 'running'))",
        )
        .fetch_all(&self.pool)
        .await
        .unwrap_or_default();
        for (run, ticket) in rows {
            let why = "the daemon stopped while this plan ran; the items that did not run are still planned";
            let _ = sqlx::query("UPDATE gc_runs SET status = 'failed', error = $2, finished_at = now() WHERE id = $1")
                .bind(run)
                .bind(why)
                .execute(&self.pool)
                .await;
            if let Err(e) = self.gc_end_ticket(ticket, State::Failed, Some(why)).await {
                eprintln!("gc: ticket {ticket}: {e}");
            }
        }
    }

    /// A new plan is waiting: the older ones that still wait are closed as superseded.
    async fn gc_supersede_others(&self, keep_run: i64, repo: &str, new_issue: &str) {
        let old: Vec<(i64, i64)> = sqlx::query_as(
            "SELECT r.id, r.ticket_id FROM gc_runs r JOIN tickets t ON t.id = r.ticket_id
             WHERE r.status = 'awaiting' AND t.state = 'awaiting_approval' AND r.id <> $1",
        )
        .bind(keep_run)
        .fetch_all(&self.pool)
        .await
        .unwrap_or_default();
        for (run, ticket) in old {
            let Ok(mut tx) = self.pool.begin().await else {
                continue;
            };
            // a person may approve at this very moment: the lock on the ticket row decides who is first
            let state: Option<String> =
                sqlx::query_scalar("SELECT state FROM tickets WHERE id = $1 FOR UPDATE")
                    .bind(ticket)
                    .fetch_optional(&mut *tx)
                    .await
                    .ok()
                    .flatten();
            if state.as_deref() != Some("awaiting_approval") {
                continue;
            }
            if self
                .set_state(
                    &mut tx,
                    ticket,
                    State::AwaitingApproval,
                    State::ClosedStale,
                    Actor::Timer,
                )
                .await
                .is_err()
            {
                continue;
            }
            let note = format!("superseded by {repo}#{new_issue}");
            let done = sqlx::query("UPDATE gc_runs SET status = 'superseded', error = $2, finished_at = coalesce(finished_at, now()) WHERE id = $1")
                .bind(run)
                .bind(&note)
                .execute(&mut *tx)
                .await;
            let _ = sqlx::query("INSERT INTO audit_events (actor, action, ticket_id, detail) VALUES ('gc', 'gc.superseded', $1, $2)")
                .bind(ticket)
                .bind(json!({"run": run, "by": note}))
                .execute(&mut *tx)
                .await;
            if done.is_ok() && tx.commit().await.is_ok() {
                self.gc_report_and_close(run, true).await;
            }
        }
    }

    // ---- D2: the approved plan --------------------------------------------------------------------------

    /// Check that what is stored is what was approved. `Err` says why not; nothing is deleted then.
    async fn gc_verify(&self, run: &GcRun, ticket_id: i64) -> Result<Vec<Stored>, String> {
        let db = |e: sqlx::Error| e.to_string();
        let gc = &self.cfg.gc;
        let stored = self.gc_stored_items(run.id).await.map_err(db)?;
        let items: Vec<Item> = stored.iter().map(|s| s.item.clone()).collect();
        let hash = plan_hash(run.until_hours, &items);
        if run.plan_hash.as_deref() != Some(hash.as_str()) {
            return Err(
                "the stored plan does not match its hash: it changed after it was made".into(),
            );
        }
        let (level, ticket_hash): (Option<i16>, Option<String>) =
            sqlx::query_as("SELECT level, plan_hash FROM tickets WHERE id = $1")
                .bind(ticket_id)
                .fetch_one(&self.pool)
                .await
                .map_err(db)?;
        if ticket_hash.as_deref() != Some(hash.as_str()) {
            return Err("the ticket was opened for a different plan than the stored one".into());
        }
        let lines: Vec<Line> = items.iter().map(Line::of).collect();
        let (needed, _) = level_for(&lines, gc.auto_bytes, &gc.policy);
        let have = level
            .and_then(|l| u8::try_from(l).ok())
            .and_then(|l| Level::try_from(l).ok())
            .unwrap_or(Level::L3);
        if needed > have {
            return Err(format!(
                "the plan needs level {} and the ticket has level {} (the settings changed since it was opened)",
                u8::from(needed),
                u8::from(have)
            ));
        }
        if needed > Level::L1 {
            let approved: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM approvals WHERE ticket_id = $1 AND plan_hash = $2 AND decision = 'approve')",
            )
            .bind(ticket_id)
            .bind(&hash)
            .fetch_one(&self.pool)
            .await
            .map_err(db)?;
            if !approved {
                return Err("nobody approved this exact plan".into());
            }
        }
        Ok(stored)
    }

    /// The `gc` job: an approved plan runs.
    pub(crate) async fn gc_job(&self, job: &ClaimedJob) -> Result<RunResult, Error> {
        let t = self.load_ticket(job.ticket_id).await?;
        if t.state != State::Queued {
            return Err(Error::WrongState {
                ticket_id: t.id,
                found: t.state,
                wanted: "queued",
            });
        }
        let Some(run) = self.gc_run_of_ticket(t.id).await? else {
            return Err(Error::Fatal(
                "this ticket has no stored cleanup plan, so nothing is deleted".into(),
            ));
        };
        if self.cfg.gc.mode != GcMode::On {
            return Err(Error::Fatal(
                "TASKLANE_GC is not on, so nothing is deleted; switch it on and press Try again"
                    .into(),
            ));
        }
        let Some(conn) = self.gc_try_lock().await? else {
            // a pass (here or on another daemon) is running; this plan goes after it
            self.queue.defer(job, 60.0).await?;
            return Ok(RunResult::Waiting);
        };
        let r = self.gc_job_locked(job, &t, &run).await;
        Self::gc_unlock(conn).await;
        r
    }

    async fn gc_job_locked(
        &self,
        job: &ClaimedJob,
        t: &crate::ctx::Ticket,
        run: &GcRun,
    ) -> Result<RunResult, Error> {
        let gc = &self.cfg.gc;
        let stored = match self.gc_verify(run, t.id).await {
            Ok(s) => s,
            Err(why) => {
                sqlx::query("UPDATE gc_runs SET status = 'refused', error = $2, finished_at = now() WHERE id = $1")
                    .bind(run.id)
                    .bind(&why)
                    .execute(&self.pool)
                    .await?;
                self.gc_audit("gc.refused", t.id, json!({"run": run.id, "why": why}))
                    .await;
                if let (Some(repo), Some(issue)) = (&run.issue_repo, &run.issue_ref) {
                    let text = format!(
                        "Refused to run this plan: {why}. Nothing was deleted.\n\n{MARKER}"
                    );
                    if let Err(e) = self.gc_comment(repo, issue, &text).await {
                        eprintln!("gc: {e}");
                    }
                }
                return Err(Error::Fatal(format!("not deleting anything: {why}")));
            }
        };
        let free_before = free_bytes(&self.gc_df_path()).await;
        sqlx::query(
            "UPDATE gc_runs SET status = 'executing', reported = false, error = NULL, free_before = $2 WHERE id = $1",
        )
        .bind(run.id)
        .bind(free_before.map(|v| v as i64))
        .execute(&self.pool)
        .await?;
        let todo: Vec<(Item, i64)> = stored
            .into_iter()
            .filter(|s| s.status == "planned" || s.status == "failed")
            .map(|s| (s.item, s.id))
            .collect();
        let until = if run.until_hours > 0 {
            run.until_hours
        } else {
            gc.policy.cache_until_hours
        };
        let totals = execute_items(
            &self.pool, &gc.docker, &gc.policy, "gc", run.id, &todo, until, gc.pause, None, true,
        )
        .await?;
        let s = self.gc_conclude(run.id, t.id, totals.interrupted).await?;
        if !s.ok {
            return Err(Error::Fatal(s.reason));
        }
        let mut tx = self.begin(job).await?;
        self.set_state(
            &mut tx,
            t.id,
            State::Queued,
            State::ClosedDone,
            Actor::Orchestrator,
        )
        .await?;
        self.audit(
            &mut tx,
            t.id,
            "ticket.closed_done",
            json!({"from": "queued", "job": "gc", "run": run.id}),
        )
        .await?;
        self.finish_job(&mut tx, job).await?;
        tx.commit().await?;
        self.gc_report_and_close(run.id, true).await;
        Ok(RunResult::Moved {
            ticket_id: t.id,
            to: State::ClosedDone,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(class: Class, reference: &str, bytes: u64) -> Item {
        Item {
            class,
            reference: reference.into(),
            image_id: String::new(),
            tags: vec![],
            bytes,
            reason: "old".into(),
            created: 0,
            keep_bytes: 0,
        }
    }

    #[test]
    fn the_title_names_the_date_count_and_size() {
        assert_eq!(
            issue_title(1_795_132_800, 12, 48_200_000_000),
            "Disk cleanup 2026-11-20: 12 items, 48.2 GB"
        );
        assert_eq!(
            issue_title(1_795_132_800, 1, 1_000_000_000),
            "Disk cleanup 2026-11-20: 1 item, 1.0 GB"
        );
    }

    #[test]
    fn the_body_holds_the_plan_the_ten_largest_and_the_hash() {
        let items: Vec<Item> = (0..14)
            .map(|n| item(Class::Image, &format!("app:t{n}"), (n + 1) * 1_000_000_000))
            .collect();
        let mut report = Report::default();
        report.images_in_use.count = 2;
        report.volumes_report_only = vec![(
            "keepme_data".into(),
            5_000_000_000,
            "not on the list".into(),
        )];
        let body = issue_body(&BodyIn {
            free_before: Some(64_000_000_000),
            state: "soft",
            items: &items,
            report: &report,
            level: Level::L2,
            why: &["the plan frees up to 105.0 GB".to_string()],
            hash: "abc123",
            budget: 20_000_000_000,
            keep_tags: 5,
            min_age_days: 7,
            emergency: false,
        });
        assert!(
            body.contains("Free space before: 64.0 GB (disk state: soft)"),
            "{body}"
        );
        assert!(body.contains("14 item(s)"));
        assert!(body.contains("| Images | 14 | 105.0 GB |"));
        assert!(body.contains("app:t13"), "largest is listed");
        assert!(body.contains("10. image `app:t4`"));
        assert!(!body.contains("app:t3`"), "only the ten largest");
        assert!(body.contains("2 in use by a container"));
        assert!(body.contains("`keepme_data` (5.0 GB)"));
        assert!(body.contains("Plan hash: `abc123`"));
        assert!(body.contains("team approver"));
        assert!(body.contains(MARKER));
    }

    #[test]
    fn the_body_says_so_when_the_critical_mark_lets_the_rebuildable_part_run() {
        let items = vec![item(Class::Image, "a", 1)];
        let body = issue_body(&BodyIn {
            free_before: None,
            state: "critical",
            items: &items,
            report: &Report::default(),
            level: Level::L3,
            why: &[],
            hash: "h",
            budget: 20_000_000_000,
            keep_tags: 5,
            min_age_days: 7,
            emergency: true,
        });
        assert!(body.contains("the disk is critical"), "{body}");
        assert!(!body.contains("nothing is deleted until"));
    }
}
