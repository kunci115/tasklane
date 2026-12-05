//! What a reviewer may hold a change back for, and how many times.
//!
//! The reviewer agent reports findings. Only a finding that is marked as blocking and falls in the
//! fixed list of [`CATEGORIES`] can send the work back to the developer; everything else (style,
//! names, another design, more scope, "ask the author first") is kept as a note and never holds the
//! change back. Each round of "changes" is counted, and the last round cannot send the work back
//! unless the problem is a bug, a security problem or a change that does not deliver the ticket,
//! so the loop always ends, and ends with a person for the cases that matter.

use serde::{Deserialize, Serialize};

/// The only things a reviewer may block a change for.
pub const CATEGORIES: [&str; 8] = [
    "ticket_mismatch", // the change does something other than the ticket and the team's messages say
    "bug",             // wrong behaviour in the lines that changed
    "security",        // injection, leaked secrets, missing authorisation in the changed lines
    "missing_tests",   // new behaviour with no test
    "breaks_existing", // changes behaviour that was not meant to change
    "repo_rules",      // the repository's own written rules (branching, gates, formatting checks)
    "performance",     // a path worse than linear on data that grows
    "criteria_unmet", // an acceptance criterion of the approved plan is not met, or cannot be told from the diff
];

/// Problems that can still stop a change in the last round, and that count in every round
/// whichever file the reviewer names. A change that does not deliver the ticket is one of them:
/// it is the failure a reviewer words differently each time, so matching it by file would let it
/// fall to a note after the first round, and merging it anyway ends with a feature nobody can use.
const HARD: [&str; 4] = ["bug", "security", "ticket_mismatch", "criteria_unmet"];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub category: String,
    /// `blocker` or `note`
    pub severity: String,
    #[serde(default)]
    pub file: String,
    pub issue: String,
}

impl Finding {
    pub fn blocks(&self) -> bool {
        self.severity == "blocker" && CATEGORIES.contains(&self.category.as_str())
    }
    fn hard(&self) -> bool {
        HARD.contains(&self.category.as_str())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Merge on: the notes are for people to read.
    Approve { notes: Vec<Finding> },
    /// Back to the developer with these, and only these.
    Changes {
        blockers: Vec<Finding>,
        notes: Vec<Finding>,
    },
    /// A bug or a security problem is still there after the last round: a person decides.
    Stop { blockers: Vec<Finding> },
}

/// What to do with a reviewer's answer. `round` is how many times the work was already sent back
/// (since the last retry by a person); `previous` are the blocking findings of the last round.
pub fn decide(
    verdict: &str,
    findings: &[Finding],
    round: u32,
    max_rounds: u32,
    previous: &[Finding],
) -> Outcome {
    if verdict == "approve" {
        return Outcome::Approve {
            notes: findings.to_vec(),
        };
    }
    let (mut blockers, mut notes) = (Vec::new(), Vec::new());
    for f in findings {
        // after the first round the reviewer checks what it asked for and bugs; a new wish does not count
        let still_asked = previous
            .iter()
            .any(|p| p.category == f.category && p.file == f.file);
        if f.blocks() && (round == 0 || f.hard() || still_asked) {
            blockers.push(f.clone());
        } else {
            notes.push(f.clone());
        }
    }
    if blockers.is_empty() {
        return Outcome::Approve { notes };
    }
    if round >= max_rounds {
        let hard: Vec<Finding> = blockers.iter().filter(|f| f.hard()).cloned().collect();
        return if hard.is_empty() {
            Outcome::Approve {
                notes: [blockers, notes].concat(),
            }
        } else {
            Outcome::Stop { blockers: hard }
        };
    }
    Outcome::Changes { blockers, notes }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(category: &str, severity: &str, file: &str) -> Finding {
        Finding {
            category: category.into(),
            severity: severity.into(),
            file: file.into(),
            issue: format!("{category} in {file}"),
        }
    }

    #[test]
    fn only_a_blocking_finding_in_the_list_sends_the_work_back() {
        let out = decide("changes", &[f("bug", "blocker", "a.py")], 0, 2, &[]);
        assert!(matches!(out, Outcome::Changes { ref blockers, .. } if blockers.len() == 1));
        // a note, a category outside the list, or no finding at all: nothing to fix
        for findings in [
            vec![f("bug", "note", "a.py")],
            vec![f("style", "blocker", "a.py")],
            vec![f("confirm_with_author", "blocker", "")],
            vec![],
        ] {
            assert!(
                matches!(
                    decide("changes", &findings, 0, 2, &[]),
                    Outcome::Approve { .. }
                ),
                "{findings:?}"
            );
        }
    }

    #[test]
    fn a_criterion_that_is_not_met_still_stops_the_last_round_like_a_bug() {
        let unmet = [f("criteria_unmet", "blocker", "")];
        assert!(matches!(
            decide("changes", &unmet, 0, 2, &[]),
            Outcome::Changes { .. }
        ));
        // in a later round a new wish is only a note, a missed criterion is not
        assert!(matches!(
            decide("changes", &unmet, 1, 2, &[]),
            Outcome::Changes { .. }
        ));
        assert!(
            matches!(decide("changes", &unmet, 2, 2, &[]), Outcome::Stop { ref blockers } if blockers.len() == 1),
            "after the last round a person decides"
        );
    }

    #[test]
    fn an_approve_stays_an_approve_whatever_it_lists() {
        let out = decide("approve", &[f("bug", "blocker", "a.py")], 0, 2, &[]);
        assert!(matches!(out, Outcome::Approve { ref notes } if notes.len() == 1));
    }

    #[test]
    fn after_the_first_round_a_new_wish_is_only_a_note_but_a_bug_still_counts() {
        let previous = [f("missing_tests", "blocker", "a.py")];
        let findings = [
            f("missing_tests", "blocker", "a.py"), // asked before, still missing
            f("performance", "blocker", "b.py"),   // new wish
            f("bug", "blocker", "c.py"),           // a bug is always worth saying
        ];
        match decide("changes", &findings, 1, 2, &previous) {
            Outcome::Changes { blockers, notes } => {
                let cats: Vec<&str> = blockers.iter().map(|b| b.category.as_str()).collect();
                assert_eq!(cats, ["missing_tests", "bug"]);
                assert_eq!(notes.len(), 1);
                assert_eq!(notes[0].category, "performance");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_change_that_does_not_deliver_the_ticket_counts_in_every_round_and_stops_at_the_last() {
        // the reviewer words it differently each round, so the file never matches the first one
        let asked = [f("ticket_mismatch", "blocker", "a.py")];
        let again = [f("ticket_mismatch", "blocker", "docs.md")];
        assert!(matches!(
            decide("changes", &again, 1, 2, &asked),
            Outcome::Changes { ref blockers, .. } if blockers.len() == 1
        ));
        assert!(matches!(
            decide("changes", &again, 2, 2, &asked),
            Outcome::Stop { ref blockers } if blockers.len() == 1
        ));
    }

    #[test]
    fn the_last_round_never_sends_the_work_back_for_anything_but_a_hard_problem() {
        let findings = [
            f("missing_tests", "blocker", "a.py"),
            f("repo_rules", "blocker", ""),
        ];
        assert!(matches!(
            decide("changes", &findings, 2, 2, &findings),
            Outcome::Approve { ref notes } if notes.len() == 2
        ));
        let with_bug = [
            f("missing_tests", "blocker", "a.py"),
            f("security", "blocker", "s.py"),
        ];
        match decide("changes", &with_bug, 2, 2, &[]) {
            Outcome::Stop { blockers } => assert_eq!(blockers.len(), 1),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn however_the_reviewer_answers_the_rounds_end() {
        // a reviewer that always finds the same blocking thing: sent back twice, then it is over
        let always = [f("missing_tests", "blocker", "a.py")];
        let mut previous: Vec<Finding> = vec![];
        let mut sent_back = 0;
        for round in 0..10 {
            match decide("changes", &always, round, 2, &previous) {
                Outcome::Changes { blockers, .. } => {
                    sent_back += 1;
                    previous = blockers;
                }
                _ => break,
            }
        }
        assert_eq!(sent_back, 2);
    }
}
