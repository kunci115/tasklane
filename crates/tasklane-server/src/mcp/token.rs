//! The personal tokens that let a developer's own AI tool act as that person (docs/design/15-mcp-for-developers.md).
//!
//! A token is `tlm_` and 64 hex characters (32 random bytes). Only its SHA-256 is kept, so a copy of the database holds
//! nothing that can be used; the last four characters are kept in the clear to tell a person's tokens apart. A token
//! has the identity and the role of the person it was made for, and nothing more: it is not a console sign-in.

use std::collections::HashMap;

use sqlx::PgPool;

use crate::reports::one_line;

/// What every token starts with: it says what the string is when somebody finds it in a file, and a secret scanner
/// can look for it.
pub const PREFIX: &str = "tlm_";
/// A person may hold this many tokens: one for each machine and tool, not an unbounded pile.
pub const MAX_PER_PERSON: i64 = 10;
/// The longest label, in characters.
const MAX_LABEL: usize = 40;
/// `last_used_at` is written at most this often for one token, so a busy client does not write on every call.
const TOUCH_SECS: f64 = 60.0;

/// Who a valid token acts as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    pub token_id: i64,
    /// What the person called the token when they made it (empty when they gave none). The audit log keeps it with every
    /// call, so the tokens of one person can be told apart: the owner's own laptop from the one given to a manager.
    pub token_label: String,
    pub principal_id: i64,
    pub channel: String,
    pub reference: String,
    pub role: String,
}

impl Caller {
    /// `channel:ref`, how the console and the audit log name a person. Cost: O(1).
    pub fn who(&self) -> String {
        format!("{}:{}", self.channel, self.reference)
    }

    /// The reporter of a ticket this person makes through MCP. The prefix keeps these apart from the tickets the same
    /// person makes in the console: a separate daily limit, and a ticket that can be told from the others. Cost: O(1).
    pub fn reporter(&self) -> String {
        format!("mcp:{}", self.who())
    }

    /// May this person answer on a ticket that is not theirs: the people who may use the message form of the console.
    /// Cost: O(1).
    pub fn is_approver(&self) -> bool {
        matches!(self.role.as_str(), "owner" | "team_approver")
    }
}

/// A token for a person, as a row of their list. Never the token itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub id: i64,
    pub hint: String,
    pub label: String,
    pub created: String,
    pub last_used: Option<String>,
}

/// A new token: `tlm_` and 32 random bytes from the operating system as hex. Cost: O(1).
pub fn generate() -> String {
    let mut buf = [0u8; 32];
    getrandom::fill(&mut buf).expect("operating system randomness");
    let mut t = String::with_capacity(PREFIX.len() + 64);
    t.push_str(PREFIX);
    for b in buf {
        t.push_str(&format!("{b:02x}"));
    }
    t
}

/// Is this string shaped like a token? A caller that sends anything else is turned away without a lookup.
/// Cost: O(1), 68 bytes.
pub fn looks_like_token(s: &str) -> bool {
    s.len() == PREFIX.len() + 64
        && s.starts_with(PREFIX)
        && s[PREFIX.len()..].bytes().all(|b| b.is_ascii_hexdigit())
}

/// A label as it is kept: one line of at most 40 characters. Cost: O(n).
pub fn clean_label(s: &str) -> String {
    one_line(s).chars().take(MAX_LABEL).collect()
}

/// Who a token acts as, and a note that it was used. Anything that is not a token, an unknown token and a revoked one
/// all answer `None`, and the caller cannot tell them apart.
/// Cost: one statement through the unique index on the hash, O(log T) for T tokens; at most one more per token per
/// minute to write `last_used_at`.
pub async fn authenticate(pool: &PgPool, token: &str) -> Option<Caller> {
    if !looks_like_token(token) {
        return None;
    }
    let found: Option<(i64, String, i64, String, String, String)> = sqlx::query_as(
        "SELECT k.id, k.label, p.id, p.channel, p.ref, p.role
         FROM api_tokens k JOIN principals p ON p.id = k.principal_id
         WHERE k.token_hash = $1",
    )
    .bind(tasklane_orchestrator::sha256_hex(token))
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    let (token_id, token_label, principal_id, channel, reference, role) = found?;
    let _ = sqlx::query(
        "UPDATE api_tokens SET last_used_at = now()
         WHERE id = $1 AND (last_used_at IS NULL OR last_used_at < now() - make_interval(secs => $2::float8))",
    )
    .bind(token_id)
    .bind(TOUCH_SECS)
    .execute(pool)
    .await;
    Some(Caller {
        token_id,
        token_label,
        principal_id,
        channel,
        reference,
        role,
    })
}

/// Make a token for a person. The token comes back once and is not kept: only its hash is. `None` when the person
/// already holds `MAX_PER_PERSON`. Cost: one statement, O(log T + t) for the t tokens the person holds.
pub async fn create(
    pool: &PgPool,
    principal_id: i64,
    label: &str,
) -> Result<Option<String>, sqlx::Error> {
    let token = generate();
    let made: Option<i64> = sqlx::query_scalar(
        "INSERT INTO api_tokens (principal_id, token_hash, hint, label)
         SELECT $1, $2, $3, $4 WHERE (SELECT count(*) FROM api_tokens WHERE principal_id = $1) < $5
         RETURNING id",
    )
    .bind(principal_id)
    .bind(tasklane_orchestrator::sha256_hex(&token))
    .bind(&token[token.len() - 4..])
    .bind(clean_label(label))
    .bind(MAX_PER_PERSON)
    .fetch_optional(pool)
    .await?;
    Ok(made.map(|_| token))
}

/// A person's tokens, oldest first. Cost: one statement through the index on the person, O(log T + t).
pub async fn list(pool: &PgPool, principal_id: i64) -> Vec<Row> {
    let rows: Vec<(i64, String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT id, hint, label,
                to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI'),
                to_char(last_used_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI')
         FROM api_tokens WHERE principal_id = $1 ORDER BY id",
    )
    .bind(principal_id)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    rows.into_iter()
        .map(|(id, hint, label, created, last_used)| Row {
            id,
            hint,
            label,
            created,
            last_used,
        })
        .collect()
}

/// How many times each token of a person was used for a tool in the last seven days, by the token's id (every `mcp.call` row
/// of the audit log has it). Revoked tokens are not in the person's list, so their calls are not asked for. Cost: one
/// statement through `audit_action_idx (action, at)`, O(m) for the m calls of the last seven days.
pub async fn calls_by_token(pool: &PgPool, who: &str) -> HashMap<i64, i64> {
    sqlx::query_as::<_, (i64, i64)>(
        "SELECT (detail->>'token')::bigint, count(*) FROM audit_events
         WHERE action = 'mcp.call' AND actor = $1 AND at > now() - interval '7 days' AND detail->>'token' IS NOT NULL
         GROUP BY 1",
    )
    .bind(who)
    .fetch_all(pool)
    .await
    .unwrap_or_default()
    .into_iter()
    .collect()
}

/// Revoke one token of a person; true when there was one. Cost: O(log T).
pub async fn revoke(pool: &PgPool, principal_id: i64, id: i64) -> bool {
    sqlx::query("DELETE FROM api_tokens WHERE id = $1 AND principal_id = $2")
        .bind(id)
        .bind(principal_id)
        .execute(pool)
        .await
        .map(|r| r.rows_affected() == 1)
        .unwrap_or(false)
}

/// Revoke every token of a person, as when they leave; how many there were. Cost: O(log T + t).
pub async fn revoke_all(pool: &PgPool, principal_id: i64) -> u64 {
    sqlx::query("DELETE FROM api_tokens WHERE principal_id = $1")
        .bind(principal_id)
        .execute(pool)
        .await
        .map(|r| r.rows_affected())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_has_its_prefix_and_is_never_the_same_twice() {
        let a = generate();
        let b = generate();
        assert!(looks_like_token(&a), "{a}");
        assert_ne!(a, b);
        assert!(a.starts_with("tlm_"));
        assert_eq!(a.len(), 68);
    }

    #[test]
    fn only_a_string_shaped_like_a_token_is_looked_up() {
        let good = format!("tlm_{}", "ab12".repeat(16));
        assert!(looks_like_token(&good));
        for bad in [
            "",
            "tlm_",
            "Bearer",
            &good[..67],
            &format!("{good}0"),
            &format!("xxx_{}", "ab12".repeat(16)),
            &format!("tlm_{}", "zz12".repeat(16)),
            &format!("tlm_{}é", "a".repeat(62)),
        ] {
            assert!(!looks_like_token(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_label_is_one_short_line() {
        assert_eq!(
            clean_label("  Budi's \n laptop\t(work) "),
            "Budi's laptop (work)"
        );
        assert_eq!(clean_label(&"x".repeat(100)).chars().count(), 40);
        assert_eq!(clean_label(""), "");
    }

    #[test]
    fn a_caller_is_named_the_way_the_console_names_a_person() {
        let c = Caller {
            token_id: 1,
            token_label: "laptop".into(),
            principal_id: 2,
            channel: "github".into(),
            reference: "alice".into(),
            role: "member".into(),
        };
        assert_eq!(c.who(), "github:alice");
        assert_eq!(c.reporter(), "mcp:github:alice");
        assert!(!c.is_approver());
        for role in ["owner", "team_approver"] {
            assert!(Caller {
                role: role.into(),
                ..c.clone()
            }
            .is_approver());
        }
    }
}
