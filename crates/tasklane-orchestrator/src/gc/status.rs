//! What the console and `/metrics` say about the cleaner, read from `gc_runs` and `gc_items`.

use sqlx::Row;

use super::planner::Report;
use super::watermark::{DiskState, Marks};
use super::GcMode;
use crate::ctx::Orchestrator;

#[derive(Debug, Clone)]
pub struct RunInfo {
    pub id: i64,
    /// The pass has started but not finished: its row exists, its numbers do not yet.
    pub running: bool,
    pub secs_ago: i64,
    pub mode: String,
    pub scope: String,
    pub trigger: String,
    pub state: String,
    pub executed: bool,
    pub status: String,
    pub free_before: Option<u64>,
    pub free_after: Option<u64>,
    pub planned: i64,
    pub planned_bytes: u64,
    pub deleted: i64,
    pub deleted_bytes: u64,
    pub skipped: i64,
    pub failed: i64,
    pub error: Option<String>,
    pub report: Report,
}

#[derive(Debug, Clone)]
pub struct ItemInfo {
    pub class: String,
    pub reference: String,
    pub bytes: u64,
    pub status: String,
    pub reason: String,
    pub error: Option<String>,
}

/// The cleanup ticket that is not finished: waiting for a person, approved and about to run, or failed.
#[derive(Debug, Clone)]
pub struct OpenCleanup {
    pub ticket_id: i64,
    /// The ticket's state (`awaiting_approval`, `queued`, `failed`).
    pub state: String,
    pub level: Option<i16>,
    pub run_id: i64,
    pub planned: i64,
    pub planned_bytes: u64,
    pub issue: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DiskStatus {
    pub mode: GcMode,
    pub state: DiskState,
    pub free: Option<u64>,
    pub marks: Marks,
    pub last: Option<RunInfo>,
    /// Seconds since the last pass that ended without a failure.
    pub last_good_secs: Option<i64>,
    /// The ten biggest items of the last pass.
    pub items: Vec<ItemInfo>,
    /// `TASKLANE_OPS_REPO`: where cleanups are opened as issues (none: the cleaner deletes by policy).
    pub ops_repo: Option<String>,
    /// The cleanup ticket still open, if any.
    pub open: Option<OpenCleanup>,
    /// `TASKLANE_GC_LEFTOVER_VOLUME_HOURS`: anonymous unused volumes older than this are cleaned in every pass (0: off).
    pub leftover_volume_hours: u64,
}

fn u(v: Option<i64>) -> Option<u64> {
    v.map(|n| n.max(0) as u64)
}

impl Orchestrator {
    pub async fn gc_status(&self) -> DiskStatus {
        self.gc_look().await;
        let gc = &self.cfg.gc;
        let row = sqlx::query(
            "SELECT id, finished_at IS NULL AS running, extract(epoch FROM now() - started_at)::bigint AS secs, mode, scope, trigger, state, executed,
                    status, free_before, free_after, planned_count, planned_bytes, deleted_count, deleted_bytes,
                    skipped_count, failed_count, error, report
             FROM gc_runs ORDER BY id DESC LIMIT 1",
        )
        .fetch_optional(&self.pool)
        .await
        .ok()
        .flatten();
        let last = row.map(|r| RunInfo {
            id: r.get("id"),
            running: r.get("running"),
            secs_ago: r.get("secs"),
            mode: r.get("mode"),
            scope: r.get("scope"),
            trigger: r.get("trigger"),
            state: r.get("state"),
            executed: r.get("executed"),
            status: r.get("status"),
            free_before: u(r.get("free_before")),
            free_after: u(r.get("free_after")),
            planned: r.get::<i32, _>("planned_count").into(),
            planned_bytes: r.get::<i64, _>("planned_bytes").max(0) as u64,
            deleted: r.get::<i32, _>("deleted_count").into(),
            deleted_bytes: r.get::<i64, _>("deleted_bytes").max(0) as u64,
            skipped: r.get::<i32, _>("skipped_count").into(),
            failed: r.get::<i32, _>("failed_count").into(),
            error: r.get("error"),
            report: serde_json::from_value(r.get("report")).unwrap_or_default(),
        });
        let items = match &last {
            Some(l) => sqlx::query(
                "SELECT class, ref, bytes, status, reason, error FROM gc_items WHERE run_id = $1
                 ORDER BY bytes DESC, ord LIMIT 10",
            )
            .bind(l.id)
            .fetch_all(&self.pool)
            .await
            .unwrap_or_default()
            .iter()
            .map(|r| ItemInfo {
                class: r.get("class"),
                reference: r.get("ref"),
                bytes: r.get::<i64, _>("bytes").max(0) as u64,
                status: r.get("status"),
                reason: r.get("reason"),
                error: r.get("error"),
            })
            .collect(),
            None => vec![],
        };
        let last_good_secs: Option<i64> = sqlx::query_scalar(
            "SELECT extract(epoch FROM now() - max(finished_at))::bigint FROM gc_runs
             WHERE status IN ('planned', 'done', 'awaiting') AND finished_at IS NOT NULL",
        )
        .fetch_one(&self.pool)
        .await
        .ok()
        .flatten();
        let open = sqlx::query(
            "SELECT r.id, r.ticket_id, t.state, t.level, r.planned_count, r.planned_bytes, r.issue_repo, r.issue_ref
             FROM gc_runs r JOIN tickets t ON t.id = r.ticket_id
             WHERE t.state NOT IN ('closed_done', 'closed_rejected', 'closed_stale', 'closed_duplicate')
             ORDER BY r.id DESC LIMIT 1",
        )
        .fetch_optional(&self.pool)
        .await
        .ok()
        .flatten()
        .map(|r| OpenCleanup {
            ticket_id: r.get("ticket_id"),
            state: r.get("state"),
            level: r.get("level"),
            run_id: r.get("id"),
            planned: r.get::<i32, _>("planned_count").into(),
            planned_bytes: r.get::<i64, _>("planned_bytes").max(0) as u64,
            issue: r
                .get::<Option<String>, _>("issue_ref")
                .map(|n| format!("{}#{n}", r.get::<Option<String>, _>("issue_repo").unwrap_or_default())),
        });
        DiskStatus {
            mode: gc.mode,
            state: gc.live.state(),
            free: gc.live.free(),
            marks: gc.marks,
            last,
            last_good_secs,
            items,
            ops_repo: gc.ops_repo.clone(),
            open,
            leftover_volume_hours: gc.policy.leftover_volume_hours,
        }
    }

    /// The cleaner's lines for `/metrics`.
    pub async fn gc_metrics(&self) -> String {
        let gc = &self.cfg.gc;
        let mut out = format!(
            "# HELP tasklane_gc_mode The disk cleaner's setting (1 for the one in force).\n# TYPE tasklane_gc_mode gauge\ntasklane_gc_mode{{mode=\"{}\"}} 1\n",
            gc.mode.as_str()
        );
        if gc.mode == GcMode::Off {
            return out;
        }
        let s = self.gc_status().await;
        if let Some(free) = s.free {
            out.push_str(&format!(
                "# HELP tasklane_disk_free_bytes Free bytes of the filesystem the cleaner watches.\n# TYPE tasklane_disk_free_bytes gauge\ntasklane_disk_free_bytes {free}\n"
            ));
        }
        out.push_str(&format!(
            "# HELP tasklane_disk_state Free-space state: 0 ok, 1 soft, 2 hard, 3 critical.\n# TYPE tasklane_disk_state gauge\ntasklane_disk_state {}\n",
            s.state as u8
        ));
        if let Some(l) = &s.last {
            out.push_str("# HELP tasklane_gc_class_bytes Bytes Docker holds per class, at the last pass.\n# TYPE tasklane_gc_class_bytes gauge\n");
            for (class, b) in [
                ("image", l.report.images.bytes),
                ("volume", l.report.volumes.bytes),
                ("build_cache", l.report.build_cache.bytes),
            ] {
                out.push_str(&format!(
                    "tasklane_gc_class_bytes{{class=\"{class}\"}} {b}\n"
                ));
            }
            out.push_str(&format!(
                "# HELP tasklane_gc_plan_items Items in the last plan.\n# TYPE tasklane_gc_plan_items gauge\ntasklane_gc_plan_items {}\n\
# HELP tasklane_gc_plan_bytes Bytes the last plan would free (an upper bound).\n# TYPE tasklane_gc_plan_bytes gauge\ntasklane_gc_plan_bytes {}\n",
                l.planned, l.planned_bytes
            ));
        }
        let (reclaimed, errors): (i64, i64) = sqlx::query_as(
            "SELECT coalesce(sum(freed) FILTER (WHERE status = 'deleted'), 0)::bigint,
                    count(*) FILTER (WHERE status = 'failed') FROM gc_items",
        )
        .fetch_one(&self.pool)
        .await
        .unwrap_or((0, 0));
        out.push_str(&format!(
            "# HELP tasklane_gc_reclaimed_bytes_total Bytes freed by deletions (kept while the plans are kept, 30 days).\n# TYPE tasklane_gc_reclaimed_bytes_total counter\ntasklane_gc_reclaimed_bytes_total {reclaimed}\n\
# HELP tasklane_gc_deletion_errors_total Deletions Docker refused or failed.\n# TYPE tasklane_gc_deletion_errors_total counter\ntasklane_gc_deletion_errors_total {errors}\n"
        ));
        if let Some(secs) = s.last_good_secs {
            out.push_str(&format!(
                "# HELP tasklane_gc_last_good_pass_seconds Seconds since a pass last ended without failing.\n# TYPE tasklane_gc_last_good_pass_seconds gauge\ntasklane_gc_last_good_pass_seconds {secs}\n"
            ));
        }
        out
    }
}
