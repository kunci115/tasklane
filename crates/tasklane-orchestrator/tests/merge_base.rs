//! Bringing the base branch into a ticket's branch when the pull request no longer merges cleanly.

use std::path::Path;
use std::process::Command;

use tasklane_orchestrator::workspace::{MergeOutcome, Workspaces};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

struct Setup {
    _dir: tempfile::TempDir,
    url: String,
    person: std::path::PathBuf,
    ws: Workspaces,
}

async fn setup() -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let remote = dir.path().join("remote.git");
    std::fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "--bare", "-q", "-b", "main", "."]);
    let url = format!("file://{}", remote.display());
    let person = dir.path().join("person");
    git(dir.path(), &["clone", "-q", &url, "person"]);
    std::fs::write(person.join("a.txt"), "one\n").unwrap();
    std::fs::write(person.join("b.txt"), "one\n").unwrap();
    git(&person, &["add", "-A"]);
    git(&person, &["commit", "-q", "-m", "base"]);
    git(&person, &["push", "-q", "origin", "HEAD:main"]);
    let ws = Workspaces::new(dir.path().join("data"));
    Setup {
        _dir: dir,
        url,
        person,
        ws,
    }
}

/// The ticket's branch changes `file`, and is pushed.
async fn ticket_branch(s: &Setup, branch: &str, file: &str) {
    let p =
        s.ws.prepare("o/r", &s.url, "main", branch, 1)
            .await
            .unwrap();
    std::fs::write(p.worktree.join(file), "bot\n").unwrap();
    assert!(s.ws.commit_all(&p, "bot change", None).await.unwrap());
    s.ws.remove_worktree(&p).await;
    s.ws.push("o/r", &s.url, branch).await.unwrap();
}

fn main_changes(s: &Setup, file: &str) {
    std::fs::write(s.person.join(file), "main\n").unwrap();
    git(&s.person, &["add", "-A"]);
    git(&s.person, &["commit", "-q", "-m", "main moved"]);
    git(&s.person, &["push", "-q", "origin", "HEAD:main"]);
}

#[tokio::test]
async fn a_base_that_moved_on_a_file_the_branch_changed_conflicts_and_the_resolution_becomes_a_merge_commit(
) {
    let s = setup().await;
    ticket_branch(&s, "tasklane/9", "a.txt").await;
    main_changes(&s, "a.txt");

    let p =
        s.ws.prepare("o/r", &s.url, "main", "tasklane/9", 2)
            .await
            .unwrap();
    let outcome = s.ws.merge_base(&p, "main").await.unwrap();
    assert_eq!(outcome, MergeOutcome::Conflicts(vec!["a.txt".into()]));
    let text = std::fs::read_to_string(p.worktree.join("a.txt")).unwrap();
    assert!(text.contains("<<<<<<<"), "{text}");

    // the developer resolves it; the runner commits the merge
    std::fs::write(p.worktree.join("a.txt"), "bot and main\n").unwrap();
    assert!(s.ws.commit_all(&p, "resolve", None).await.unwrap());
    let mirror = p.mirror.clone();
    s.ws.remove_worktree(&p).await;
    let head = s.ws.head("o/r", "tasklane/9").await.unwrap();
    // a merge commit: the commit itself and its two parents
    let line = git(&mirror, &["rev-list", "--parents", "-n", "1", &head]);
    assert_eq!(line.split_whitespace().count(), 3, "{line}");
}

#[tokio::test]
async fn a_base_that_moved_elsewhere_merges_cleanly_and_one_that_did_not_move_is_up_to_date() {
    let s = setup().await;
    ticket_branch(&s, "tasklane/9", "a.txt").await;

    // nothing moved: nothing to bring
    let p =
        s.ws.prepare("o/r", &s.url, "main", "tasklane/9", 2)
            .await
            .unwrap();
    assert_eq!(
        s.ws.merge_base(&p, "main").await.unwrap(),
        MergeOutcome::UpToDate
    );
    s.ws.remove_worktree(&p).await;

    // main changed another file: it goes in without a conflict, staged for the commit
    main_changes(&s, "b.txt");
    let p =
        s.ws.prepare("o/r", &s.url, "main", "tasklane/9", 3)
            .await
            .unwrap();
    assert_eq!(
        s.ws.merge_base(&p, "main").await.unwrap(),
        MergeOutcome::Clean
    );
    assert!(s.ws.commit_all(&p, "merge main", None).await.unwrap());
    assert_eq!(
        std::fs::read_to_string(p.worktree.join("b.txt")).unwrap(),
        "main\n"
    );
    assert_eq!(
        std::fs::read_to_string(p.worktree.join("a.txt")).unwrap(),
        "bot\n"
    );
    s.ws.remove_worktree(&p).await;
}

#[tokio::test]
async fn a_conflicting_file_is_named_as_it_is_on_disk_even_with_letters_git_would_quote() {
    let s = setup().await;
    std::fs::write(s.person.join("café.txt"), "one\n").unwrap();
    git(&s.person, &["add", "-A"]);
    git(&s.person, &["commit", "-q", "-m", "add"]);
    git(&s.person, &["push", "-q", "origin", "HEAD:main"]);
    ticket_branch(&s, "tasklane/9", "café.txt").await;
    main_changes(&s, "café.txt");
    let p =
        s.ws.prepare("o/r", &s.url, "main", "tasklane/9", 2)
            .await
            .unwrap();
    assert_eq!(
        s.ws.merge_base(&p, "main").await.unwrap(),
        MergeOutcome::Conflicts(vec!["café.txt".into()])
    );
    assert!(p.worktree.join("café.txt").exists());
    s.ws.remove_worktree(&p).await;
}

#[tokio::test]
async fn a_file_the_base_deleted_conflicts_without_any_marker_in_the_files() {
    let s = setup().await;
    ticket_branch(&s, "tasklane/9", "a.txt").await;
    git(&s.person, &["rm", "-q", "a.txt"]);
    git(&s.person, &["commit", "-q", "-m", "delete"]);
    git(&s.person, &["push", "-q", "origin", "HEAD:main"]);
    let p =
        s.ws.prepare("o/r", &s.url, "main", "tasklane/9", 2)
            .await
            .unwrap();
    assert_eq!(
        s.ws.merge_base(&p, "main").await.unwrap(),
        MergeOutcome::Conflicts(vec!["a.txt".into()])
    );
    let text = std::fs::read_to_string(p.worktree.join("a.txt")).unwrap();
    assert!(
        !text.contains("<<<<<<<"),
        "nothing a person could edit: {text}"
    );
    s.ws.remove_worktree(&p).await;
}

#[tokio::test]
async fn a_merge_that_leaves_the_tree_as_it_was_is_still_committed_and_a_merge_not_yet_pushed_counts_as_ahead(
) {
    let s = setup().await;
    ticket_branch(&s, "tasklane/9", "a.txt").await;
    main_changes(&s, "a.txt");
    let p =
        s.ws.prepare("o/r", &s.url, "main", "tasklane/9", 2)
            .await
            .unwrap();
    assert!(matches!(
        s.ws.merge_base(&p, "main").await.unwrap(),
        MergeOutcome::Conflicts(_)
    ));
    // every conflict resolved in favour of the branch: the tree is the branch's own
    std::fs::write(p.worktree.join("a.txt"), "bot\n").unwrap();
    assert!(s.ws.commit_all(&p, "keep ours", None).await.unwrap());
    let mirror = p.mirror.clone();
    s.ws.remove_worktree(&p).await;
    let head = s.ws.head("o/r", "tasklane/9").await.unwrap();
    let line = git(&mirror, &["rev-list", "--parents", "-n", "1", &head]);
    assert_eq!(line.split_whitespace().count(), 3, "a merge commit: {line}");

    // not pushed: the next checkout finds the base already in, and knows the merge is ours
    let p =
        s.ws.prepare("o/r", &s.url, "main", "tasklane/9", 3)
            .await
            .unwrap();
    assert_eq!(
        s.ws.merge_base(&p, "main").await.unwrap(),
        MergeOutcome::UpToDate
    );
    assert!(s.ws.ahead_of_source(&p).await);
    s.ws.remove_worktree(&p).await;
}
