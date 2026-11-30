//! What decides which ticket goes first: how urgent it looks, and which other tickets it waits for.
//!
//! Both are plain rules on the issue's labels and text; no model is asked. A person can always
//! override the priority, and a dependency only ever comes from what a person wrote.

/// The priority of a ticket nobody has said anything about. The scale is 0 to 100.
pub const NORMAL: i16 = 50;

/// How many tickets one ticket may wait for.
const MAX_DEPENDENCIES: usize = 10;

/// Words before the issue numbers that say "this waits for them".
const WAITS: [&str; 11] = [
    "blocked by",
    "blocked on",
    "depends on",
    "depend on",
    "waiting for",
    "requires",
    "needs",
    "after",
    "menunggu",
    "setelah",
    "bergantung pada",
];

/// The issue numbers (`#12`) a text says it waits for, in the order written, without repeats.
/// Only a plain `#12` counts: `org/other#12` is another repository and is left alone.
pub fn depends_on(text: &str) -> Vec<String> {
    let lower = text.to_lowercase();
    let mut out: Vec<String> = Vec::new();
    for line in lower.lines() {
        for phrase in WAITS {
            let mut from = 0;
            while let Some(at) = line[from..].find(phrase) {
                let start = from + at;
                let end = start + phrase.len();
                from = end;
                // a whole word: "afternoon" is not "after"
                let before_ok = line[..start]
                    .chars()
                    .next_back()
                    .is_none_or(|c| !c.is_alphanumeric());
                let after_ok = line[end..]
                    .chars()
                    .next()
                    .is_none_or(|c| !c.is_alphanumeric());
                if !before_ok || !after_ok {
                    continue;
                }
                for n in numbers_after(&line[end..]) {
                    if !out.contains(&n) && out.len() < MAX_DEPENDENCIES {
                        out.push(n);
                    }
                }
            }
        }
    }
    out
}

/// Words that may stand between the phrase and the number (`depends on issue #12`).
const FILLERS: [&str; 7] = [
    "issue ",
    "isu ",
    "ticket ",
    "tiket ",
    "pull request ",
    "pr ",
    "nomor ",
];

/// `#12, #13 and #14` right after a phrase; stops at the first thing that is not a number or a joiner.
fn numbers_after(s: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut rest = s.trim_start_matches([' ', ':', '\t']);
    // "bergantung pada issue #197", "depends on ticket #12": a word that names what the number is
    for filler in FILLERS {
        if let Some(r) = rest.strip_prefix(filler) {
            rest = r.trim_start_matches([' ', '\t']);
            break;
        }
    }
    while let Some(after_hash) = rest.strip_prefix('#') {
        let digits: String = after_hash
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        if digits.is_empty() || digits.len() > 9 {
            break;
        }
        // not "#12abc"
        let tail = &after_hash[digits.len()..];
        if tail.chars().next().is_some_and(char::is_alphanumeric) {
            break;
        }
        found.push(digits.trim_start_matches('0').to_string());
        if found.last().is_some_and(String::is_empty) {
            found.pop();
        }
        rest = tail;
        let mut next = rest.trim_start_matches([' ', '\t']);
        let mut joined = false;
        for joiner in [",", "&", "and ", "dan ", "/"] {
            if let Some(r) = next.strip_prefix(joiner) {
                next = r.trim_start_matches([' ', '\t']);
                joined = true;
                break;
            }
        }
        if !joined {
            break;
        }
        rest = next;
    }
    found
}

/// Words in a label or title that make a ticket more or less urgent: (word, points).
const SIGNALS: [(&str, i16); 18] = [
    ("urgent", 40),
    ("critical", 40),
    ("p0", 40),
    ("blocker", 40),
    ("outage", 40),
    ("hotfix", 40),
    ("sev1", 40),
    ("high", 20),
    ("p1", 20),
    ("important", 20),
    ("security", 20),
    ("bug", 10),
    ("defect", 10),
    ("regression", 10),
    ("low", -20),
    ("p3", -20),
    ("minor", -20),
    ("nice to have", -20),
];

/// The priority of a ticket, 0 to 100, and why. `min_level` is the floor a security alert gives
/// (1 for an ordinary issue).
pub fn score(labels: &[String], title: &str, min_level: i16) -> (i16, Vec<String>) {
    let mut points = NORMAL;
    let mut why = Vec::new();
    // words that push equally hard count once ("p0" and "critical" are one signal)
    let mut seen: Vec<i16> = Vec::new();
    for (word, pts) in SIGNALS {
        let hit = labels.iter().any(|l| has_word(&l.to_lowercase(), word))
            || has_word(&title.to_lowercase(), word);
        if hit && !seen.contains(&pts) {
            points += pts;
            why.push(format!("{word} ({pts:+})"));
            seen.push(pts);
        }
    }
    if min_level >= 2 {
        points += 30;
        why.push("made from a security alert (+30)".into());
    }
    (points.clamp(0, 100), why)
}

/// `word` as a whole word of `text` (a label such as `priority: high` or `p1-critical` counts).
fn has_word(text: &str, word: &str) -> bool {
    let mut from = 0;
    while let Some(at) = text[from..].find(word) {
        let start = from + at;
        let end = start + word.len();
        let before = text[..start].chars().next_back();
        let after = text[end..].chars().next();
        if before.is_none_or(|c| !c.is_alphanumeric()) && after.is_none_or(|c| !c.is_alphanumeric())
        {
            return true;
        }
        from = end;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_text_names_what_it_waits_for() {
        assert_eq!(depends_on("Blocked by #12"), ["12"]);
        // a word that says what the number is may come first
        assert_eq!(
            depends_on("Bergantung pada issue #197. Jangan mulai sebelum itu selesai."),
            ["197"]
        );
        assert_eq!(
            depends_on("this depends on ticket #12 and #13"),
            ["12", "13"]
        );
        assert!(depends_on("depends on issue tracking").is_empty());
        assert_eq!(
            depends_on("this depends on #12, #13 and #14."),
            ["12", "13", "14"]
        );
        assert_eq!(depends_on("Menunggu #7 dan #8"), ["7", "8"]);
        assert_eq!(depends_on("requires: #5\nafter #5\nsetelah #6"), ["5", "6"]);
    }

    #[test]
    fn only_a_plain_number_after_a_whole_phrase_counts() {
        assert!(depends_on("afternoon #12").is_empty());
        assert!(depends_on("see #12").is_empty(), "no phrase, no dependency");
        assert!(depends_on("depends on org/other#12").is_empty());
        assert!(depends_on("depends on #12abc").is_empty());
        assert!(depends_on("depends on #").is_empty());
        assert!(depends_on("fixes #12, which needs the login page").is_empty());
        assert_eq!(depends_on("depends on #007"), ["7"]);
    }

    #[test]
    fn a_ticket_waits_for_a_few_tickets_at_most() {
        let t = (1..40)
            .map(|n| format!("#{n}"))
            .collect::<Vec<_>>()
            .join(", ");
        assert_eq!(
            depends_on(&format!("blocked by {t}")).len(),
            MAX_DEPENDENCIES
        );
    }

    #[test]
    fn an_ordinary_issue_is_normal_and_urgent_words_move_it() {
        let l = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(score(&[], "Change the card layout", 1).0, NORMAL);
        let (p, why) = score(&l(&["urgent", "bug"]), "Login is broken", 1);
        assert_eq!(p, 100, "{why:?}");
        assert_eq!(score(&l(&["priority: high"]), "x", 1).0, 70);
        assert_eq!(score(&l(&["bug"]), "x", 1).0, 60);
        assert_eq!(score(&l(&["P3-minor"]), "x", 1).0, 30);
        assert_eq!(score(&[], "Outage on the booking page", 1).0, 90);
    }

    #[test]
    fn two_words_for_the_same_urgency_count_once() {
        let l = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(score(&l(&["p0", "critical", "blocker"]), "x", 1).0, 90);
    }

    #[test]
    fn a_security_alert_goes_first_and_the_score_stays_on_the_scale() {
        assert_eq!(score(&[], "CVE in a dependency", 2).0, 80);
        let l = vec!["critical".to_string(), "bug".to_string()];
        assert_eq!(score(&l, "Production outage", 3).0, 100);
        assert!(score(&["low".to_string()], "minor, low", 1).0 >= 0);
        assert!(!has_word("highway", "high"));
    }
}
