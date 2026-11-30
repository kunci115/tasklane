//! JSON endpoints: health, the report button, and source webhooks.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth::verify_hs256;
use crate::tickets::{create_ticket, CreateError, Created};
use crate::{now_unix, AppState};

/// Just `/healthz` and `/readyz`: all a worker-role process serves.
pub fn health_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/readyz", get(ready))
}

pub fn routes() -> Router<Arc<AppState>> {
    health_routes()
        .route("/metrics", get(metrics))
        .route("/api/v1/audit", get(crate::siem::audit_export))
        .route(
            "/api/v1/alerts",
            post(crate::siem::alert).layer(DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/api/v1/report",
            post(report).layer(DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/api/v1/webhook/source",
            post(webhook).layer(DefaultBodyLimit::max(1024 * 1024)),
        )
}

/// What `/metrics` answers to a caller, or `None` to let it through. With `TASKLANE_METRICS_OPEN=1`
/// anybody is let in and no token is asked for. Otherwise the endpoint is off (404) unless
/// `TASKLANE_METRICS_TOKEN` is set (16 characters or more), and then the caller must send it as
/// `Authorization: Bearer <token>` (401 when it does not).
/// Cost: O(1) for the open and the off cases, O(length of the token) for the comparison, which takes
/// the same time whatever the caller sent.
fn metrics_gate(open: bool, want: Option<&str>, authorization: Option<&str>) -> Option<StatusCode> {
    use subtle::ConstantTimeEq;
    if open {
        return None;
    }
    let Some(want) = want else {
        return Some(StatusCode::NOT_FOUND);
    };
    let got = authorization
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("");
    let same: bool = got.as_bytes().ct_eq(want.as_bytes()).into();
    if same {
        None
    } else {
        Some(StatusCode::UNAUTHORIZED)
    }
}

/// Prometheus text metrics, gated by `metrics_gate`: off unless a token or the open setting is on.
async fn metrics(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let authorization = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    if let Some(refusal) = metrics_gate(st.metrics_open, st.metrics_token.as_deref(), authorization)
    {
        return refusal.into_response();
    }
    let pool = st.orch.pool();
    let mut out = String::new();
    let rows = |sql: &'static str| async move {
        sqlx::query_as::<_, (String, i64)>(sql)
            .fetch_all(pool)
            .await
            .unwrap_or_default()
    };
    out.push_str(
        "# HELP tasklane_up Is the daemon answering.\n# TYPE tasklane_up gauge\ntasklane_up 1\n",
    );
    out.push_str("# HELP tasklane_tickets Tickets by state.\n# TYPE tasklane_tickets gauge\n");
    for (state, n) in rows("SELECT state, count(*) FROM tickets GROUP BY state").await {
        out.push_str(&format!("tasklane_tickets{{state=\"{state}\"}} {n}\n"));
    }
    out.push_str("# HELP tasklane_jobs Queue jobs by status.\n# TYPE tasklane_jobs gauge\n");
    let mut by_status = rows("SELECT status, count(*) FROM jobs GROUP BY status").await;
    // every status is always there, 0 included: a rule that asks whether anything is running needs the series to exist
    // while nothing is
    for status in ["queued", "running", "done", "failed", "stopped"] {
        if !by_status.iter().any(|(s, _)| s == status) {
            by_status.push((status.to_string(), 0));
        }
    }
    by_status.sort();
    for (status, n) in by_status {
        out.push_str(&format!("tasklane_jobs{{status=\"{status}\"}} {n}\n"));
    }
    out.push_str(
        "# HELP tasklane_repositories Repositories by mode.\n# TYPE tasklane_repositories gauge\n",
    );
    for (mode, n) in
        rows("SELECT mode, count(*) FROM services WHERE NOT archived GROUP BY mode").await
    {
        out.push_str(&format!("tasklane_repositories{{mode=\"{mode}\"}} {n}\n"));
    }
    let (tokens, runs): (i64, i64) = (
        sqlx::query_scalar("SELECT coalesce(sum(tokens_used), 0)::bigint FROM tickets")
            .fetch_one(pool)
            .await
            .unwrap_or(0),
        sqlx::query_scalar("SELECT count(*) FROM runs")
            .fetch_one(pool)
            .await
            .unwrap_or(0),
    );
    out.push_str(&format!(
        "# HELP tasklane_model_tokens_total Model tokens used by all tickets.\n# TYPE tasklane_model_tokens_total counter\ntasklane_model_tokens_total {tokens}\n\
# HELP tasklane_model_runs_total Model runs recorded.\n# TYPE tasklane_model_runs_total counter\ntasklane_model_runs_total {runs}\n"
    ));
    out.push_str(&outcome_metrics(pool).await);
    let paused = st.orch.is_paused().await.unwrap_or(false);
    out.push_str(&crate::ops::collect(pool, paused).await.prometheus());
    out.push_str(&st.orch.gc_metrics().await);
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4",
        )],
        out,
    )
        .into_response()
}

/// How well the pipeline does its job, from the audit log: the numbers to watch when a prompt, a model
/// or a setting changes. "First try" means merged with one development attempt, no red CI and no
/// reviewer request for changes.
async fn outcome_metrics(pool: &sqlx::PgPool) -> String {
    let mut out = String::new();
    let (merged, first_try, failed, rounds): (i64, i64, i64, i64) = sqlx::query_as(
        // One pass over the events of the merged tickets (O(E) for E such events), not two lookups per ticket: with
        // only a time index the per-ticket form read the whole log once for each merged ticket, O(tickets x events).
        "WITH m AS (SELECT DISTINCT ticket_id FROM audit_events WHERE action = 'ticket.merged'),
              per AS (
                SELECT a.ticket_id,
                  count(*) FILTER (WHERE a.action = 'ticket.developing') AS attempts,
                  bool_or(a.action = 'ticket.ci_red' OR (a.action = 'ticket.reviewed' AND a.detail->>'verdict' = 'changes')) AS redone
                FROM audit_events a JOIN m ON m.ticket_id = a.ticket_id
                GROUP BY a.ticket_id)
         SELECT (SELECT count(*) FROM m),
                (SELECT count(*) FROM per WHERE attempts <= 1 AND NOT redone),
                (SELECT count(DISTINCT ticket_id) FROM audit_events WHERE action = 'ticket.failed'),
                (SELECT coalesce(sum(attempts), 0)::bigint FROM per)",
    )
    .fetch_one(pool)
    .await
    .unwrap_or((0, 0, 0, 0));
    out.push_str(&format!(
        "# HELP tasklane_tickets_merged Tickets that ended merged.\n# TYPE tasklane_tickets_merged gauge\ntasklane_tickets_merged {merged}\n\
# HELP tasklane_tickets_merged_first_try Merged with one attempt, no red CI, no requested changes.\n# TYPE tasklane_tickets_merged_first_try gauge\ntasklane_tickets_merged_first_try {first_try}\n\
# HELP tasklane_tickets_failed Tickets that needed a person after failing.\n# TYPE tasklane_tickets_failed gauge\ntasklane_tickets_failed {failed}\n\
# HELP tasklane_merged_dev_attempts Development attempts spent on merged tickets.\n# TYPE tasklane_merged_dev_attempts gauge\ntasklane_merged_dev_attempts {rounds}\n"
    ));
    // Time from the issue reaching tasklane to the merge, and what people decided on the way: the
    // numbers that show whether the agents save a person's time or only move the work around.
    let (n_merge, sum_merge, max_merge): (i64, f64, f64) = sqlx::query_as(
        "SELECT count(*), coalesce(sum(s), 0)::float8, coalesce(max(s), 0)::float8 FROM (
           SELECT extract(epoch FROM (min(a.at) - t.created_at)) AS s
           FROM audit_events a JOIN tickets t ON t.id = a.ticket_id
           WHERE a.action = 'ticket.merged' GROUP BY t.id, t.created_at) x",
    )
    .fetch_one(pool)
    .await
    .unwrap_or((0, 0.0, 0.0));
    out.push_str(&format!(
        "# HELP tasklane_merge_seconds_sum Seconds from ticket creation to its merge, summed over merged tickets.\n# TYPE tasklane_merge_seconds_sum gauge\ntasklane_merge_seconds_sum {sum_merge:.0}\n\
# HELP tasklane_merge_seconds_count Merged tickets counted in the sum.\n# TYPE tasklane_merge_seconds_count gauge\ntasklane_merge_seconds_count {n_merge}\n\
# HELP tasklane_merge_seconds_max The slowest merged ticket.\n# TYPE tasklane_merge_seconds_max gauge\ntasklane_merge_seconds_max {max_merge:.0}\n"
    ));
    out.push_str("# HELP tasklane_decisions What people decided on plans and diffs.\n# TYPE tasklane_decisions gauge\n");
    let decisions: Vec<(String, i64)> = sqlx::query_as(
        "SELECT coalesce(detail->>'decision', 'unknown'), count(*) FROM audit_events WHERE action = 'ticket.decided' GROUP BY 1",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    for (d, n) in decisions {
        let d: String = d.chars().filter(char::is_ascii_alphanumeric).collect();
        out.push_str(&format!("tasklane_decisions{{decision=\"{d}\"}} {n}\n"));
    }
    out.push_str("# HELP tasklane_reviews Reviewer verdicts.\n# TYPE tasklane_reviews gauge\n");
    let verdicts: Vec<(String, i64)> = sqlx::query_as(
        "SELECT coalesce(detail->>'verdict', 'unknown'), count(*) FROM audit_events WHERE action = 'ticket.reviewed' GROUP BY 1",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    for (v, n) in verdicts {
        let v: String = v.chars().filter(char::is_ascii_alphanumeric).collect();
        out.push_str(&format!("tasklane_reviews{{verdict=\"{v}\"}} {n}\n"));
    }
    let (ci_red,): (i64,) =
        sqlx::query_as("SELECT count(*) FROM audit_events WHERE action = 'ticket.ci_red'")
            .fetch_one(pool)
            .await
            .unwrap_or((0,));
    out.push_str(&format!(
        "# HELP tasklane_ci_red Times a pull request's CI came back red.\n# TYPE tasklane_ci_red gauge\ntasklane_ci_red {ci_red}\n"
    ));
    out.push_str(
        "# HELP tasklane_role_tokens Model tokens by role.\n# TYPE tasklane_role_tokens gauge\n",
    );
    let roles: Vec<(String, i64)> = sqlx::query_as(
        "SELECT actor, coalesce(sum(coalesce((usage->>'tokens_in')::bigint, 0) + coalesce((usage->>'tokens_out')::bigint, 0)), 0)::bigint
         FROM runs GROUP BY actor",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    for (role, n) in roles {
        let role: String = role
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        out.push_str(&format!("tasklane_role_tokens{{role=\"{role}\"}} {n}\n"));
    }
    out
}

async fn ready(State(st): State<Arc<AppState>>) -> Response {
    if st.orch.is_draining() {
        return (StatusCode::SERVICE_UNAVAILABLE, "draining").into_response();
    }
    match sqlx::query_scalar::<_, i32>("SELECT 1")
        .fetch_one(st.orch.pool())
        .await
    {
        Ok(_) if st.orch.plugins_ready().await => (StatusCode::OK, "ready").into_response(),
        Ok(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            "a plug-in is not answering",
        )
            .into_response(),
        Err(_) => (StatusCode::SERVICE_UNAVAILABLE, "database unavailable").into_response(),
    }
}

fn err(status: StatusCode, msg: &str) -> Response {
    (status, Json(json!({"error": msg}))).into_response()
}

#[derive(Deserialize)]
struct ReportIn {
    title: String,
    #[serde(default)]
    body: String,
}

/// The "report a problem" button. The app signs a short token (HS256) with a
/// secret it shares with tasklane. Claims: `iss` = platform name, `sub` = the
/// reporter, `svc` = the repository the report is for, `exp`. The app, not the
/// browser, decides `svc`, so a reporter cannot aim a report at another repository.
async fn report(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(input): Json<ReportIn>,
) -> Response {
    let Some(token) = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
    else {
        return err(StatusCode::UNAUTHORIZED, "missing bearer token");
    };
    // The issuer is read from the unverified payload only to choose which secret to check with.
    let iss = token
        .split('.')
        .nth(1)
        .and_then(base64_decode)
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| v.get("iss").and_then(Value::as_str).map(str::to_string));
    let Some(secret) = iss.as_ref().and_then(|i| st.jwt_secrets.get(i)) else {
        return err(StatusCode::UNAUTHORIZED, "unknown platform");
    };
    let claims = match verify_hs256(token, secret.as_bytes(), now_unix()) {
        Ok(c) => c,
        Err(_) => return err(StatusCode::UNAUTHORIZED, "invalid token"),
    };
    let (Some(sub), Some(svc)) = (
        claims.get("sub").and_then(Value::as_str),
        claims.get("svc").and_then(Value::as_str),
    ) else {
        return err(StatusCode::UNAUTHORIZED, "token needs sub and svc");
    };
    let reporter = format!("{}:{}", iss.as_deref().unwrap_or(""), sub);
    let via = format!("{} by {}", iss.as_deref().unwrap_or(""), sub);
    match create_ticket(
        &st.orch,
        svc,
        &reporter,
        &input.title,
        &input.body,
        &via,
        st.user_daily_limit,
    )
    .await
    {
        Ok(Created::New(reference)) => (
            StatusCode::CREATED,
            Json(json!({"ref": reference, "duplicate": false})),
        )
            .into_response(),
        Ok(Created::Duplicate(reference)) => (
            StatusCode::OK,
            Json(json!({"ref": reference, "duplicate": true})),
        )
            .into_response(),
        Err(CreateError::BadTitle) => err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "title must be 1 to 200 characters",
        ),
        Err(CreateError::BodyTooLong) => err(StatusCode::UNPROCESSABLE_ENTITY, "body is too long"),
        Err(CreateError::UnknownService) => err(StatusCode::NOT_FOUND, "unknown service"),
        Err(CreateError::ReadOnlyService) => err(
            StatusCode::CONFLICT,
            "this service is not accepting reports",
        ),
        Err(CreateError::LimitReached) => {
            err(StatusCode::TOO_MANY_REQUESTS, "daily report limit reached")
        }
        Err(CreateError::Source) => err(StatusCode::BAD_GATEWAY, "could not create the ticket"),
        Err(CreateError::Db) => err(StatusCode::INTERNAL_SERVER_ERROR, "database error"),
    }
}

fn base64_decode(s: &str) -> Option<Vec<u8>> {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;
    URL_SAFE_NO_PAD.decode(s).ok()
}

/// Webhooks from the ticket source: the plug-in checks the signature; a valid
/// event makes the sync job look at that item right away.
async fn webhook(State(st): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> Response {
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine;
    let hdrs: serde_json::Map<String, Value> = headers
        .iter()
        .filter_map(|(k, v)| {
            v.to_str()
                .ok()
                .map(|v| (k.as_str().to_string(), Value::String(v.to_string())))
        })
        .collect();
    let r = st
        .orch
        .source_call(
            "verify_webhook",
            json!({"headers": hdrs, "body_b64": STANDARD.encode(&body)}),
        )
        .await;
    let event = match r {
        Ok(v) => v,
        Err(_) => return err(StatusCode::UNAUTHORIZED, "not accepted"),
    };
    let ev = event.get("event").cloned().unwrap_or(Value::Null);
    if let (Some(service), Some(reference), Some(kind)) = (
        ev.get("service").and_then(Value::as_str),
        ev.get("ref").and_then(Value::as_str),
        ev.get("kind").and_then(Value::as_str),
    ) {
        if matches!(kind, "issue" | "comment" | "label") {
            if let Err(e) = st.orch.note_issue(service, reference).await {
                eprintln!("webhook: {e}");
            }
        }
    }
    StatusCode::ACCEPTED.into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "metrics-token-for-tests-1234";

    #[test]
    fn metrics_do_not_exist_without_a_token_and_need_it_with_one() {
        assert_eq!(metrics_gate(false, None, None), Some(StatusCode::NOT_FOUND));
        assert_eq!(
            metrics_gate(false, None, Some("Bearer anything")),
            Some(StatusCode::NOT_FOUND),
            "a header does not turn the endpoint on"
        );
        assert_eq!(
            metrics_gate(false, Some(TOKEN), None),
            Some(StatusCode::UNAUTHORIZED)
        );
        assert_eq!(
            metrics_gate(
                false,
                Some(TOKEN),
                Some("Bearer wrong-token-of-the-same-size")
            ),
            Some(StatusCode::UNAUTHORIZED)
        );
        assert_eq!(
            metrics_gate(false, Some(TOKEN), Some(TOKEN)),
            Some(StatusCode::UNAUTHORIZED),
            "the word Bearer is part of the header"
        );
        assert_eq!(
            metrics_gate(false, Some(TOKEN), Some(&format!("Bearer {TOKEN}"))),
            None
        );
    }

    #[test]
    fn open_metrics_ask_for_no_token_whatever_was_sent() {
        assert_eq!(metrics_gate(true, None, None), None);
        assert_eq!(metrics_gate(true, Some(TOKEN), None), None);
        assert_eq!(metrics_gate(true, Some(TOKEN), Some("Bearer wrong")), None);
    }
}
