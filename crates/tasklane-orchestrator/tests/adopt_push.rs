//! A person fixes a pull request's branch by hand: the next run starts from their commit.

use std::path::Path;
use std::process::Command;

use tasklane_orchestrator::workspace::Workspaces;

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

#[tokio::test]
async fn the_work_goes_on_from_a_commit_a_person_pushed_and_never_from_an_older_copy() {
    let dir = tempfile::tempdir().unwrap();
    let remote = dir.path().join("remote.git");
    std::fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "--bare", "-q", "-b", "main", "."]);
    let url = format!("file://{}", remote.display());

    // a person's own clone, to make the first commit and later to fix the branch
    let person = dir.path().join("person");
    git(dir.path(), &["clone", "-q", &url, "person"]);
    std::fs::write(person.join("base.txt"), "base\n").unwrap();
    git(&person, &["add", "-A"]);
    git(&person, &["commit", "-q", "-m", "base"]);
    git(&person, &["push", "-q", "origin", "HEAD:main"]);

    let ws = Workspaces::new(dir.path().join("data"));
    // tasklane's first run: it commits and pushes its branch
    let p = ws
        .prepare("o/r", &url, "main", "tasklane/1", 1)
        .await
        .unwrap();
    assert!(!p.adopted);
    std::fs::write(p.worktree.join("bot.txt"), "bot\n").unwrap();
    assert!(ws.commit_all(&p, "bot change", None).await.unwrap());
    ws.remove_worktree(&p).await;
    ws.push("o/r", &url, "tasklane/1").await.unwrap();

    // nothing changed on the source: its own copy is used
    let p = ws
        .prepare("o/r", &url, "main", "tasklane/1", 2)
        .await
        .unwrap();
    assert!(!p.adopted);
    ws.remove_worktree(&p).await;
    let ours = ws.head("o/r", "tasklane/1").await.unwrap();

    // a person fixes the branch by hand and pushes
    git(&person, &["fetch", "-q", "origin"]);
    git(
        &person,
        &["checkout", "-q", "-B", "tasklane/1", "origin/tasklane/1"],
    );
    std::fs::write(person.join("fix.txt"), "fix\n").unwrap();
    git(&person, &["add", "-A"]);
    git(&person, &["commit", "-q", "-m", "fix ci"]);
    git(&person, &["push", "-q", "origin", "tasklane/1"]);
    let theirs = git(&person, &["rev-parse", "HEAD"]);
    assert_ne!(ours, theirs);

    let p = ws
        .prepare("o/r", &url, "main", "tasklane/1", 3)
        .await
        .unwrap();
    assert!(p.adopted, "their commit was not picked up");
    assert!(p.worktree.join("fix.txt").exists() && p.worktree.join("bot.txt").exists());
    ws.remove_worktree(&p).await;
    assert_eq!(ws.head("o/r", "tasklane/1").await.unwrap(), theirs);

    // and a copy that is ahead of the source (not pushed yet) is kept
    let p = ws
        .prepare("o/r", &url, "main", "tasklane/1", 4)
        .await
        .unwrap();
    assert!(!p.adopted);
    std::fs::write(p.worktree.join("more.txt"), "more\n").unwrap();
    assert!(ws.commit_all(&p, "more", None).await.unwrap());
    ws.remove_worktree(&p).await;
    let ahead = ws.head("o/r", "tasklane/1").await.unwrap();
    let p = ws
        .prepare("o/r", &url, "main", "tasklane/1", 5)
        .await
        .unwrap();
    assert!(!p.adopted);
    ws.remove_worktree(&p).await;
    assert_eq!(ws.head("o/r", "tasklane/1").await.unwrap(), ahead);
}

#[tokio::test]
async fn before_a_push_our_older_copy_moves_to_the_commit_a_person_pushed() {
    let dir = tempfile::tempdir().unwrap();
    let remote = dir.path().join("remote.git");
    std::fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "--bare", "-q", "-b", "main", "."]);
    let url = format!("file://{}", remote.display());
    let person = dir.path().join("person");
    git(dir.path(), &["clone", "-q", &url, "person"]);
    std::fs::write(person.join("base.txt"), "base\n").unwrap();
    git(&person, &["add", "-A"]);
    git(&person, &["commit", "-q", "-m", "base"]);
    git(&person, &["push", "-q", "origin", "HEAD:main"]);

    let ws = Workspaces::new(dir.path().join("data"));
    let p = ws
        .prepare("o/r", &url, "main", "tasklane/2", 1)
        .await
        .unwrap();
    std::fs::write(p.worktree.join("bot.txt"), "bot\n").unwrap();
    assert!(ws.commit_all(&p, "bot change", None).await.unwrap());
    ws.remove_worktree(&p).await;
    ws.push("o/r", &url, "tasklane/2").await.unwrap();
    assert_eq!(
        ws.adopt_remote_tip("o/r", &url, "tasklane/2")
            .await
            .unwrap(),
        None
    );

    git(&person, &["fetch", "-q", "origin"]);
    git(
        &person,
        &["checkout", "-q", "-B", "tasklane/2", "origin/tasklane/2"],
    );
    std::fs::write(person.join("fix.txt"), "fix\n").unwrap();
    git(&person, &["add", "-A"]);
    git(&person, &["commit", "-q", "-m", "fix ci"]);
    git(&person, &["push", "-q", "origin", "tasklane/2"]);
    let theirs = git(&person, &["rev-parse", "HEAD"]);

    // the push of the older copy would be refused; adopting first makes it a no-op
    assert_eq!(
        ws.adopt_remote_tip("o/r", &url, "tasklane/2")
            .await
            .unwrap(),
        Some(theirs.clone())
    );
    assert_eq!(ws.head("o/r", "tasklane/2").await.unwrap(), theirs);
    ws.push("o/r", &url, "tasklane/2").await.unwrap();
    assert_eq!(
        ws.adopt_remote_tip("o/r", &url, "tasklane/2")
            .await
            .unwrap(),
        None
    );
}
