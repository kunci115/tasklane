//! The Markdown reading of the Ask page's script has no DOM, so it is tested under Node (`assets/ask.test.js`):
//! what it reads, that it never throws, and that its cost grows with the length of the text and not with its
//! square. Skipped, with a note, where Node (version 20 or newer) is not installed.

use std::process::Command;

#[test]
fn the_markdown_reading_of_the_ask_script_passes_its_tests() {
    let version = match Command::new("node").arg("--version").output() {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        _ => {
            eprintln!("skipped: node is not installed");
            return;
        }
    };
    let major: u32 = version
        .trim()
        .trim_start_matches('v')
        .split('.')
        .next()
        .and_then(|m| m.parse().ok())
        .unwrap_or(0);
    if major < 20 {
        eprintln!("skipped: node {version} is older than 20");
        return;
    }
    let out = Command::new("node")
        .args(["--test", "assets/ask.test.js"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("node runs");
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
