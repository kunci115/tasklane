//! D3: the steward reads a cleanup plan that needs a person, before anyone is asked to approve it.
//!
//! The orchestrator gathers the facts with plain queries (nothing here asks a model for a fact), runs the
//! steward on them, posts the answer as a comment on the issue and stores it on the `gc_runs` row. Two fixed
//! rules can only raise the recommendation: a planned name that a ticket mentioned in the last seven days,
//! and a plan three times the size of the usual pass. Whatever the steward says (or fails to say), the
//! approval is the ordinary one and a person decides.

use serde_json::{json, Value};
use sqlx::Row;
use tasklane_core::Level;

use super::{bullets, marked, plain, Answer, Ask, Rec};
use crate::gc::planner::{Class, Item, Report};
use crate::Orchestrator;

/// How many items the steward is shown by name.
const LISTED: usize = 25;
/// A plan this many times the usual size is held.
const SIZE_RATIO_HOLD: f64 = 3.0;

/// What the review is about.
pub(crate) struct PlanIn<'a> {
    pub run_id: i64,
    pub ticket_id: i64,
    pub repo: &'a str,
    pub issue: &'a str,
    pub title: &'a str,
    pub items: &'a [Item],
    pub report: &'a Report,
    pub level: Level,
    pub why: &'a [String],
    pub free_before: Option<u64>,
    pub state: &'a str,
}

fn clip(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// The names of a plan that a ticket could mention: every reference and every tag, lowercased, at least four
/// characters (a shorter one matches anything).
fn names_of(items: &[Item]) -> Vec<String> {
    let mut v: Vec<String> = items
        .iter()
        .flat_map(|i| std::iter::once(i.reference.clone()).chain(i.tags.iter().cloned()))
        .map(|n| n.to_lowercase())
        .filter(|n| n.chars().count() >= 4 && n.chars().count() <= 200)
        .collect();
    v.sort();
    v.dedup();
    v.truncate(500);
    v
}

/// What the plan looks like next to the usual passes: `(usual bytes, ratio)`, `None` while there are fewer
/// than two earlier passes to compare with.
fn ratio(bytes: u64, earlier: &[u64]) -> Option<(u64, f64)> {
    if earlier.len() < 2 {
        return None;
    }
    let usual = earlier.iter().sum::<u64>() / earlier.len() as u64;
    (usual > 0).then_some((usual, bytes as f64 / usual as f64))
}

fn class_totals(items: &[Item], class: Class) -> Value {
    let (n, b) = items
        .iter()
        .filter(|i| i.class == class)
        .fold((0u64, 0u64), |(n, b), i| (n + 1, b + i.bytes));
    json!({"items": n, "bytes": b})
}

impl Orchestrator {
    /// The facts the steward is given, and the recommendation the fixed rules already imply.
    pub(crate) async fn steward_plan_facts(
        &self,
        i: &PlanIn<'_>,
    ) -> Result<(Value, Rec, Vec<String>), sqlx::Error> {
        let total: u64 = i.items.iter().map(|x| x.bytes).sum();
        let mut largest: Vec<&Item> = i.items.iter().collect();
        largest.sort_by_key(|x| std::cmp::Reverse(x.bytes));
        let largest: Vec<Value> = largest
            .iter()
            .take(LISTED)
            .map(|x| {
                json!({"class": x.class.as_str(), "ref": clip(&x.reference, 200), "bytes": x.bytes,
                       "reason": clip(&x.reason, 200)})
            })
            .collect();

        // the last five passes that had a plan, before this one
        let rows = sqlx::query(
            "SELECT to_char(started_at, 'YYYY-MM-DD') AS day, status, planned_count::bigint AS items, planned_bytes,
                    deleted_bytes, level
             FROM gc_runs WHERE id <> $1 AND planned_count > 0 ORDER BY id DESC LIMIT 5",
        )
        .bind(i.run_id)
        .fetch_all(&self.pool)
        .await?;
        let earlier: Vec<u64> = rows
            .iter()
            .map(|r| r.get::<i64, _>("planned_bytes").max(0) as u64)
            .collect();
        let passes: Vec<Value> = rows
            .iter()
            .map(|r| {
                json!({"day": r.get::<String, _>("day"), "status": r.get::<String, _>("status"),
                       "planned_items": r.get::<i64, _>("items"), "planned_bytes": r.get::<i64, _>("planned_bytes"),
                       "deleted_bytes": r.get::<i64, _>("deleted_bytes"), "level": r.get::<Option<i16>, _>("level")})
            })
            .collect();
        let usual = ratio(total, &earlier);

        // one query for every name: which tickets touched in the last 7 days mention one (a cleanup ticket
        // lists the names itself and does not count)
        let names = names_of(i.items);
        let recent: Vec<Value> = if names.is_empty() {
            vec![]
        } else {
            sqlx::query(
                "SELECT n.name, s.external_id, t.external_ref,
                        round((extract(epoch FROM now() - t.updated_at) / 86400)::numeric, 1)::float8 AS days
                 FROM unnest($1::text[]) AS n(name)
                 JOIN tickets t ON t.updated_at > now() - interval '7 days'
                  AND strpos(lower(coalesce(t.title, '') || ' ' || coalesce(t.plan_text, '') || ' ' || coalesce(t.last_error, '')), n.name) > 0
                 JOIN services s ON s.id = t.service_id
                 WHERE NOT EXISTS (SELECT 1 FROM gc_runs r WHERE r.ticket_id = t.id)
                 ORDER BY t.updated_at DESC LIMIT 20",
            )
            .bind(&names)
            .fetch_all(&self.pool)
            .await?
            .iter()
            .map(|r| {
                json!({"name": clip(&r.get::<String, _>("name"), 200),
                       "ticket": format!("{}#{}", r.get::<String, _>("external_id"), r.get::<String, _>("external_ref")),
                       "touched_days_ago": r.get::<f64, _>("days")})
            })
            .collect()
        };

        let with_data: Vec<Value> = i
            .items
            .iter()
            .filter(|x| x.class == Class::Volume && x.bytes > 0)
            .map(|x| json!({"name": clip(&x.reference, 200), "bytes": x.bytes}))
            .collect();

        let r = i.report;
        let facts = json!({
            "mode": "plan",
            "ticket": i.title,
            "disk": {"free_bytes": i.free_before, "state": i.state},
            "plan": {
                "items": i.items.len(), "bytes": total, "level": u8::from(i.level), "why": i.why,
                "by_class": {"image": class_totals(i.items, Class::Image),
                             "build_cache": class_totals(i.items, Class::BuildCache),
                             "volume": class_totals(i.items, Class::Volume)},
                "largest": largest,
            },
            "kept": {
                "images_in_use": r.images_in_use.count, "images_protected": r.images_protected.count,
                "images_young_or_newest": r.images_young.count + r.images_newest.count,
                "volumes_in_use": r.volumes_in_use.count, "volumes_protected": r.volumes_protected.count,
                "volumes_young": r.volumes_young.count,
                "volumes_report_only": r.volumes_report_only.iter().take(8)
                    .map(|(n, b, w)| json!({"name": clip(n, 200), "bytes": b, "why": clip(w, 200)})).collect::<Vec<_>>(),
            },
            "last_passes": passes,
            "usual_bytes": usual.map(|u| u.0),
            "size_ratio": usual.map(|u| (u.1 * 100.0).round() / 100.0),
            "recent_ticket_use": recent,
            "volumes_with_data": with_data,
        });

        let mut floor = Rec::Approve;
        let mut why = vec![];
        if !recent.is_empty() {
            floor = Rec::Hold;
            why.push("a planned name appears in a ticket touched in the last 7 days".to_string());
        }
        if usual.is_some_and(|u| u.1 >= SIZE_RATIO_HOLD) {
            floor = Rec::Hold;
            why.push(format!(
                "the plan is {SIZE_RATIO_HOLD} times the usual size or more"
            ));
        }
        Ok((facts, floor, why))
    }

    /// Review a plan that waits for a person. Never fails the pass: whatever goes wrong, the approval goes on and
    /// the comment says so. The status on the run is `pending` while this runs (set when the ticket was made)
    /// and `done` or `unavailable` after the comment is on the issue.
    pub(crate) async fn steward_review_plan(&self, i: &PlanIn<'_>) {
        let (facts, floor, floor_why) = match self.steward_plan_facts(i).await {
            Ok(f) => f,
            Err(e) => {
                self.steward_plan_settle(
                    i,
                    &format!("the facts could not be gathered: {e}"),
                    &Value::Null,
                )
                .await;
                return;
            }
        };
        let t = self.load_ticket(i.ticket_id).await.ok();
        let profile = match &t {
            Some(t) => self.profile_for(t).await,
            None => json!({}),
        };
        let asked = self
            .steward_ask(Ask {
                mode: "plan",
                key: format!("steward-g{}", i.run_id),
                service: i.repo,
                reference: i.issue,
                title: i.title,
                facts: &facts,
                profile,
                ticket_id: Some(i.ticket_id),
            })
            .await;
        match asked {
            Ok(a) => {
                let rec = a.rec.max(floor);
                let raised = (rec > a.rec).then(|| floor_why.join("; "));
                let text = plan_comment(&a, rec, raised.as_deref());
                let stored = json!({
                    "answer": {"recommendation": a.rec.as_str(), "summary": a.summary, "risks": a.risks,
                               "anomalies": a.anomalies.iter().map(|x| json!({"key": x.key, "text": x.text})).collect::<Vec<_>>(),
                               "questions": a.questions},
                    "raised_by_rule": raised, "facts": facts,
                });
                self.steward_plan_post(i, &text).await;
                let _ = sqlx::query(
                    "UPDATE gc_runs SET steward_status = 'done', steward_recommendation = $2, steward_result = $3, steward_note = NULL WHERE id = $1",
                )
                .bind(i.run_id)
                .bind(rec.as_str())
                .bind(&stored)
                .execute(&self.pool)
                .await;
                self.gc_audit(
                    "steward.reviewed",
                    i.ticket_id,
                    json!({"run": i.run_id, "recommendation": rec.as_str(), "model_said": a.rec.as_str(), "raised": raised}),
                )
                .await;
            }
            Err(why) => self.steward_plan_settle(i, &why, &facts).await,
        }
    }

    /// No review: say so on the issue, store why, and let the approval go on.
    async fn steward_plan_settle(&self, i: &PlanIn<'_>, why: &str, facts: &Value) {
        let why: String = why.chars().take(300).collect();
        let text = marked(format!(
            "No steward review was available ({}). The approval goes on without it; a person decides on the plan above.\n",
            plain(&why)
        ));
        self.steward_plan_post(i, &text).await;
        let _ = sqlx::query(
            "UPDATE gc_runs SET steward_status = 'unavailable', steward_note = $2, steward_result = $3 WHERE id = $1",
        )
        .bind(i.run_id)
        .bind(&why)
        .bind((!facts.is_null()).then(|| json!({"facts": facts})))
        .execute(&self.pool)
        .await;
        self.gc_audit(
            "steward.unavailable",
            i.ticket_id,
            json!({"run": i.run_id, "why": why}),
        )
        .await;
    }

    async fn steward_plan_post(&self, i: &PlanIn<'_>, text: &str) {
        if let Err(e) = self.gc_comment(i.repo, i.issue, text).await {
            eprintln!("steward: {e}");
        }
    }
}

/// The comment on the issue. The orchestrator writes it from the structured answer.
pub(crate) fn plan_comment(a: &Answer, rec: Rec, raised: Option<&str>) -> String {
    let mut t = String::from(
        "**Steward review.** Advice only: the steward reads the plan and cannot approve, run or change anything. A person decides.\n\n",
    );
    t.push_str(&format!(
        "Recommendation: **{}**\n\n{}\n",
        rec.as_str(),
        plain(&a.summary)
    ));
    if let Some(why) = raised {
        t.push_str(&format!(
            "\nThe steward said {}; a fixed rule raised it to {}: {}.\n",
            a.rec.as_str(),
            rec.as_str(),
            why
        ));
    }
    bullets("Risks:", &a.risks, &mut t);
    bullets(
        "Odd compared with the last passes:",
        &a.anomalies
            .iter()
            .map(|x| x.text.clone())
            .collect::<Vec<_>>(),
        &mut t,
    );
    bullets(
        "Questions for the person who decides:",
        &a.questions,
        &mut t,
    );
    marked(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_usual_size_needs_two_earlier_passes() {
        assert_eq!(ratio(30, &[]), None);
        assert_eq!(ratio(30, &[10]), None);
        assert_eq!(ratio(30, &[10, 10]), Some((10, 3.0)));
        assert_eq!(
            ratio(5, &[0, 0]),
            None,
            "a usual size of nothing says nothing"
        );
    }

    #[test]
    fn short_names_are_not_matched_against_tickets() {
        let mk = |r: &str, tags: &[&str]| Item {
            class: Class::Image,
            reference: r.into(),
            image_id: String::new(),
            tags: tags.iter().map(|t| t.to_string()).collect(),
            bytes: 1,
            reason: String::new(),
            created: 0,
            keep_bytes: 0,
        };
        let n = names_of(&[mk("ab", &["App:T1", "app:t1"]), mk("sha256:abc", &[])]);
        assert_eq!(n, vec!["app:t1", "sha256:abc"]);
    }

    #[test]
    fn the_comment_names_the_rule_that_raised_the_recommendation() {
        let a = Answer {
            rec: Rec::Approve,
            summary: "Looks normal @owner.".into(),
            risks: vec![],
            anomalies: vec![],
            questions: vec!["Is app:t1 still used?".into()],
        };
        let t = plan_comment(&a, Rec::Hold, Some("a planned name appears in a ticket"));
        assert!(t.contains("Recommendation: **hold**"), "{t}");
        assert!(
            t.contains("The steward said approve; a fixed rule raised it to hold"),
            "{t}"
        );
        assert!(!t.contains("@o"), "no live mention: {t}");
        assert!(t.contains("Is app:t1 still used?") && t.contains(crate::MARKER));
        let t = plan_comment(&a, Rec::Approve, None);
        assert!(!t.contains("raised"));
    }
}
