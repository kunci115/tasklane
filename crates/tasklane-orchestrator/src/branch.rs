//! The name of the branch a ticket's work goes on.
//!
//! Some repositories check branch names in CI (the name says where the branch was cut from, for
//! example), so the name comes from a pattern set per repository in the console. The pattern is
//! plain text with these placeholders:
//!
//! * `{id}`: the ticket's number in tasklane
//! * `{issue}`: the issue's number in the ticket source
//! * `{slug}`: the issue title, lower case, words joined by `-`
//! * `{type}`: `fix` when the issue carries a bug label, else `feature`
//!
//! A pattern must contain `{id}` or `{issue}`, so two tickets never share a branch.

use serde_json::Value;

/// The name used when a repository sets no pattern.
pub const DEFAULT_PATTERN: &str = "tasklane/{id}";

const SLUG_MAX: usize = 40;
const PLACEHOLDERS: [&str; 4] = ["{id}", "{issue}", "{slug}", "{type}"];
const TYPES: [&str; 2] = ["feature", "fix"];

/// The pattern of a repository: the one saved in its profile when it is valid, else the default.
pub fn pattern_of(profile: &Value) -> &str {
    profile
        .get("branch_pattern")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty() && valid_pattern(p).is_ok())
        .unwrap_or(DEFAULT_PATTERN)
}

/// Where a repository wants pull requests now: the branch set in the console, else its default branch.
pub fn wanted_base(profile: &Value, facts: &Value) -> String {
    profile
        .get("target_branch")
        .and_then(Value::as_str)
        .filter(|b| !b.is_empty())
        .or_else(|| facts.get("default_branch").and_then(Value::as_str))
        .unwrap_or("main")
        .to_string()
}

/// Whether work recorded on `branch`, cut from `base`, no longer fits what the repository asks for
/// (its target branch or its name pattern changed since). Such work starts again on a retry.
pub fn outdated(
    profile: &Value,
    facts: &Value,
    id: i64,
    issue: &str,
    branch: &str,
    base: Option<&str>,
) -> bool {
    base.is_some_and(|b| !b.is_empty() && b != wanted_base(profile, facts))
        || !fits(pattern_of(profile), id, issue, branch)
}

/// A name git accepts as a branch and that is safe on a command line.
fn usable(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 200
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'))
        && !name.starts_with(['-', '/', '.'])
        && !name.ends_with(['/', '.'])
        && !name.ends_with(".lock")
        && !name.contains("..")
        && !name.contains("//")
        && !name.contains("/.")
}

/// Says what is wrong with a pattern a person typed, or nothing.
pub fn valid_pattern(p: &str) -> Result<(), &'static str> {
    if p.len() > 100 {
        return Err("the branch name pattern is longer than 100 characters");
    }
    if !p.contains("{id}") && !p.contains("{issue}") {
        return Err(
            "the branch name pattern needs {id} or {issue}, so two tickets never share a branch",
        );
    }
    if p.matches("{slug}").count() > 1 {
        return Err("the branch name pattern may use {slug} once");
    }
    let mut bare = p.to_string();
    for ph in PLACEHOLDERS {
        bare = bare.replace(ph, "x");
    }
    if !usable(&bare) {
        return Err("the branch name pattern may use letters, digits, . _ / - and the placeholders {id} {issue} {slug} {type} only");
    }
    Ok(())
}

/// The issue number as it goes into a name: letters and digits only, the ticket's own number if nothing is left.
fn issue_part(issue: &str, id: i64) -> String {
    let s: String = issue.chars().filter(char::is_ascii_alphanumeric).collect();
    if s.is_empty() {
        id.to_string()
    } else {
        s
    }
}

fn slug_of(title: &str) -> String {
    let mut out = String::new();
    for c in title.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
        if out.len() >= SLUG_MAX {
            break;
        }
    }
    let out = out.trim_end_matches('-');
    if out.is_empty() {
        "change".to_string()
    } else {
        out.to_string()
    }
}

fn type_of(labels: &[String]) -> &'static str {
    let bug = labels.iter().any(|l| {
        let l = l.to_lowercase();
        l.contains("bug") || l.contains("defect") || l.contains("regression") || l == "fix"
    });
    if bug {
        "fix"
    } else {
        "feature"
    }
}

/// The branch name for a ticket. Falls back to the default name if the pattern gives nothing usable.
pub fn build(pattern: &str, id: i64, issue: &str, title: &str, labels: &[String]) -> String {
    let name = pattern
        .replace("{id}", &id.to_string())
        .replace("{issue}", &issue_part(issue, id))
        .replace("{type}", type_of(labels))
        .replace("{slug}", &slug_of(title));
    if valid_pattern(pattern).is_ok() && usable(&name) {
        name
    } else {
        DEFAULT_PATTERN.replace("{id}", &id.to_string())
    }
}

/// Whether `branch` is a name this pattern gives for this ticket (whatever the title was then).
pub fn fits(pattern: &str, id: i64, issue: &str, branch: &str) -> bool {
    TYPES.iter().any(|ty| {
        let p = pattern
            .replace("{id}", &id.to_string())
            .replace("{issue}", &issue_part(issue, id))
            .replace("{type}", ty);
        match p.split_once("{slug}") {
            None => p == branch,
            Some((pre, post)) => {
                branch.len() > pre.len() + post.len()
                    && branch.starts_with(pre)
                    && branch.ends_with(post)
                    && branch[pre.len()..branch.len() - post.len()]
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_default_name_is_the_ticket_number() {
        assert_eq!(
            build(DEFAULT_PATTERN, 288, "818", "Anything", &[]),
            "tasklane/288"
        );
        assert_eq!(pattern_of(&json!({})), DEFAULT_PATTERN);
        assert_eq!(pattern_of(&json!({"branch_pattern": ""})), DEFAULT_PATTERN);
    }

    #[test]
    fn a_pattern_gives_type_issue_and_slug() {
        let p = "{type}/{issue}-{slug}";
        assert_eq!(
            build(p, 288, "818", "Perubahan Fitur card member", &[]),
            "feature/818-perubahan-fitur-card-member"
        );
        assert_eq!(
            build(
                p,
                9,
                "12",
                "Login: crash on  empty e-mail!",
                &["Bug".into()]
            ),
            "fix/12-login-crash-on-empty-e-mail"
        );
    }

    #[test]
    fn a_slug_is_cut_short_and_never_empty() {
        let long = "word ".repeat(30);
        let name = build("feature/{issue}-{slug}", 1, "5", &long, &[]);
        assert!(name.len() <= "feature/5-".len() + SLUG_MAX, "{name}");
        assert!(!name.ends_with('-'));
        assert_eq!(
            build("feature/{issue}-{slug}", 1, "5", "修正", &[]),
            "feature/5-change"
        );
    }

    #[test]
    fn an_issue_reference_keeps_letters_and_digits_only() {
        assert_eq!(build("fix/{issue}", 7, "PROJ-12", "t", &[]), "fix/PROJ12");
        assert_eq!(build("fix/{issue}", 7, "../..", "t", &[]), "fix/7");
    }

    #[test]
    fn bad_patterns_are_refused_and_never_used() {
        for p in [
            "feature/{slug}",
            "-x/{id}",
            "a..b/{id}",
            "x/{id}/",
            "x y/{id}",
            "{id}.lock",
            "x/{id}{other}",
            "{slug}-{slug}-{id}",
            "/x/{id}",
            "x/.{id}",
        ] {
            assert!(valid_pattern(p).is_err(), "{p}");
            assert_eq!(build(p, 3, "4", "t", &[]), "tasklane/3", "{p}");
        }
        assert!(valid_pattern(&format!("{}/{{id}}", "a".repeat(100))).is_err());
        assert_eq!(
            pattern_of(&json!({"branch_pattern": "feature/{slug}"})),
            DEFAULT_PATTERN
        );
        for p in ["tasklane/{id}", "{type}/{issue}-{slug}", "bot/{id}_{slug}"] {
            assert!(valid_pattern(p).is_ok(), "{p}");
        }
    }

    #[test]
    fn fits_tells_a_name_of_this_pattern_from_another() {
        let p = "{type}/{issue}-{slug}";
        assert!(fits(p, 288, "818", "feature/818-perubahan-fitur"));
        assert!(fits(p, 288, "818", "fix/818-x"));
        assert!(!fits(p, 288, "818", "tasklane/288"));
        assert!(!fits(p, 288, "818", "feature/819-perubahan"));
        assert!(!fits(p, 288, "818", "feature/818-"));
        assert!(!fits(p, 288, "818", "feature/818-A/b"));
        assert!(fits(DEFAULT_PATTERN, 288, "818", "tasklane/288"));
        assert!(!fits(DEFAULT_PATTERN, 288, "818", "tasklane/2889"));
    }

    #[test]
    fn work_is_outdated_when_the_target_or_the_pattern_changed() {
        let facts = json!({"default_branch": "main"});
        let none = json!({});
        assert!(!outdated(
            &none,
            &facts,
            288,
            "818",
            "tasklane/288",
            Some("main")
        ));
        assert!(!outdated(&none, &facts, 288, "818", "tasklane/288", None));
        let dev = json!({"target_branch": "dev"});
        assert!(outdated(
            &dev,
            &facts,
            288,
            "818",
            "tasklane/288",
            Some("main")
        ));
        assert!(!outdated(
            &dev,
            &facts,
            288,
            "818",
            "tasklane/288",
            Some("dev")
        ));
        let named = json!({"target_branch": "dev", "branch_pattern": "{type}/{issue}-{slug}"});
        assert!(outdated(
            &named,
            &facts,
            288,
            "818",
            "tasklane/288",
            Some("dev")
        ));
        assert!(!outdated(
            &named,
            &facts,
            288,
            "818",
            "feature/818-card-member",
            Some("dev")
        ));
        assert_eq!(wanted_base(&none, &json!({})), "main");
    }
}
