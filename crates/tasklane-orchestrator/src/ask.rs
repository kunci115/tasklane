//! Questions about a repository, answered by a read-only agent run. No ticket,
//! no approval, no change: the agent sees a detached checkout of the base branch.

use serde_json::{json, Value};

use crate::{Error, Orchestrator};

/// How an ask is run when a person watches it from the console: the key it can be stopped by, and where the
/// engine's events go. Such a run answers in Markdown, piece by piece, and is given the repository's tools
/// for the `ask` role. A question from a chat group is never watched this way and gets no tools: anyone in the
/// group can ask, so what a tool reads (money, internal notes) must not be reachable from there.
pub(crate) struct Watched {
    pub key: String,
    pub events: tokio::sync::mpsc::UnboundedSender<Value>,
}

impl Orchestrator {
    /// Answer `question` about `service` (a registry `external_id`). `asker` is
    /// only recorded in the audit log.
    pub async fn ask(&self, service: &str, question: &str, _asker: &str) -> Result<String, Error> {
        self.ask_run(service, question, None).await
    }

    /// One read-only run on the repository's code; the question may carry earlier messages of a conversation.
    /// Cost: a constant number of queries and plug-in calls, one checkout, and the run (the engine's).
    pub(crate) async fn ask_run(
        &self,
        service: &str,
        question: &str,
        watched: Option<Watched>,
    ) -> Result<String, Error> {
        let row: Option<(i64, Value, Value)> = sqlx::query_as("SELECT id, facts, agent_profile FROM services WHERE source = $1 AND external_id = $2 AND NOT archived")
            .bind(&self.cfg.source_name)
            .bind(service)
            .fetch_optional(&self.pool)
            .await?;
        let Some((service_id, facts, profile)) = row else {
            return Err(Error::Fatal(format!("unknown service {service}")));
        };
        let base = facts
            .get("default_branch")
            .and_then(Value::as_str)
            .unwrap_or("main")
            .to_string();

        let token = self
            .source
            .call("mint_run_token", json!({"service": service, "permissions": ["contents:read"], "ttl_secs": self.cfg.token_ttl_secs}), self.cfg.call_timeout)
            .await?;
        let token = token
            .get("token")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::BadOutput("mint_run_token without token".into()))?
            .to_string();
        let url = self
            .source
            .call(
                "repo_url",
                json!({"service": service, "token": token}),
                self.cfg.call_timeout,
            )
            .await?;
        let url = url
            .get("url")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::BadOutput("repo_url without url".into()))?
            .to_string();

        let prepared = self
            .ws
            .prepare_readonly(service, &url, &base, service_id)
            .await?;
        let mut params = json!({
            "role": "ask",
            "ticket": {"service": service, "ref": "", "title": "", "body": "", "comments": []},
            "question": question,
            "references": self.references_for(service).await,
            "profile": crate::memory::with_notes(&self.pool, &self.cfg.source_name, service, &profile).await.unwrap_or(profile.clone()),
            "workspace": prepared.worktree,
            "budget": {"max_secs": self.cfg.call_timeout.as_secs(), "max_tokens": 100000},
            "read_only": true
        });
        let out = match watched {
            Some(w) => {
                params["stream"] = json!(true);
                params["run_key"] = json!(w.key);
                params["tools"] = json!(self.tools_for(service, "ask").await);
                self.engine
                    .call_events("run", params, self.cfg.call_timeout, w.events)
                    .await
            }
            None => self.engine.call("run", params, self.cfg.call_timeout).await,
        };
        self.ws.remove_worktree(&prepared).await;
        let out = out?;
        self.count_tool_calls(&out).await;
        let answer = out
            .get("answer")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::BadOutput("ask without answer".into()))?
            .to_string();
        Ok(answer)
    }
}
