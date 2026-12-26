//! Tests of the `commit`, `worktree` and `secrets` commands on real folders and Git repositories.

#![forbid(unsafe_code)]
#![cfg(any(feature = "secrets", feature = "tool-git", feature = "worktree"))]
#![allow(
    clippy::let_underscore_must_use,
    clippy::unwrap_used,
    reason = "test code"
)]

#[path = "support/user_dirs.rs"]
mod user_dirs;

use std::{
    ffi::OsStr,
    fs,
    path::PathBuf,
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
};

use self::user_dirs::set_home;

/// A home directory and a workspace, which are removed at the end of the test.
struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("oms-next-workspace-{}-{id}", std::process::id()));
        fs::create_dir_all(dir.join("home")).unwrap();
        fs::create_dir_all(dir.join("workspace")).unwrap();
        Self(dir)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join("workspace").join(name)
    }

    fn write(&self, name: &str, text: &str) {
        fs::write(self.path(name), text).unwrap();
    }

    /// Run `program` in the workspace, for a user who has nothing else.
    fn run<S: AsRef<OsStr>>(&self, program: &str, args: impl IntoIterator<Item = S>) -> Output {
        let mut command = Command::new(program);
        set_home(&mut command, &self.0.join("home"))
            .current_dir(self.0.join("workspace"))
            .args(args)
            .output()
            .unwrap()
    }

    /// Run `oms-next` and return its output, which must be a success.
    fn oms_next(&self, args: &[&str]) -> String {
        let output = self.run(env!("CARGO_BIN_EXE_oms-next"), args);
        succeeded(args, output)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn succeeded(args: &[&str], output: Output) -> String {
    assert!(
        output.status.success(),
        "{args:?}: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[cfg(any(feature = "tool-git", feature = "worktree"))]
impl Fixture {
    /// A repository with one commit, which has the file `tracked.txt`.
    fn with_repository() -> Self {
        let fixture = Self::new();
        fixture.git(&["init", "--quiet", "--initial-branch", "main"]);
        for (key, value) in [
            ("user.name", "Test"),
            ("user.email", "test@example.com"),
            ("commit.gpgsign", "false"),
            ("core.autocrlf", "false"),
        ] {
            fixture.git(&["config", key, value]);
        }
        fixture.write("tracked.txt", "first\n");
        fixture.git(&["add", "tracked.txt"]);
        fixture.git(&["commit", "--quiet", "--message", "first"]);
        fixture
    }

    fn git(&self, args: &[&str]) -> String {
        succeeded(args, self.run("git", args))
    }
}

#[cfg(feature = "tool-git")]
#[test]
fn commit_all_leaves_new_files_out() {
    let fixture = Fixture::with_repository();
    fixture.write("removed.txt", "old\n");
    fixture.git(&["add", "removed.txt"]);
    fixture.git(&["commit", "--quiet", "--message", "second"]);

    fixture.write("tracked.txt", "changed\n");
    fixture.write(".env", "TOKEN=secret\n");
    // Its removal is staged already, so there is nothing left to stage.
    fixture.git(&["rm", "--quiet", "removed.txt"]);
    fixture.oms_next(&["commit", "--all", "--message", "fix: change a file"]);

    let committed = fixture.git(&["show", "--name-status", "--format=", "HEAD"]);
    assert_eq!(committed, "D\tremoved.txt\nM\ttracked.txt\n");
    assert_eq!(fixture.git(&["status", "--porcelain"]), "?? .env\n");
}

#[cfg(feature = "worktree")]
mod worktree {
    use serde_json::Value;

    use super::*;

    /// Create a worktree, and return its ID and folder.
    fn add(fixture: &Fixture, branch: &str) -> (String, PathBuf) {
        let created = fixture.oms_next(&["--json", "wt", "add", branch]);
        let created: Value = serde_json::from_str(&created).unwrap();
        let text = |key: &str| created[key].as_str().unwrap().to_owned();
        (text("id"), PathBuf::from(text("path")))
    }

    #[test]
    fn add_checks_out_a_branch_that_exists() {
        let fixture = Fixture::with_repository();
        fixture.git(&["branch", "there"]);
        fixture.write("tracked.txt", "second\n");
        fixture.git(&["commit", "--quiet", "--all", "--message", "second"]);

        let (_, existing) = add(&fixture, "there");
        let (_, new) = add(&fixture, "new");
        let content = |dir: PathBuf| fs::read_to_string(dir.join("tracked.txt")).unwrap();
        assert_eq!(content(existing), "first\n");
        assert_eq!(content(new), "second\n");
    }

    #[test]
    fn clear_keeps_worktrees_with_changes_and_names_what_it_would_remove() {
        let fixture = Fixture::with_repository();
        let (clean_id, clean) = add(&fixture, "clean");
        let (changed_id, changed) = add(&fixture, "changed");
        fs::write(changed.join("work.txt"), "not committed\n").unwrap();

        let preview = fixture.oms_next(&["wt", "clear", "--all", "--dry-run"]);
        assert!(
            preview.contains(&format!("would remove {clean_id}")),
            "{preview}"
        );
        assert!(preview.contains(&format!("kept {changed_id}")), "{preview}");
        assert!(clean.exists() && changed.exists());

        fixture.oms_next(&["wt", "clear", "--all"]);
        assert!(!clean.exists());
        assert!(changed.join("work.txt").exists());

        fixture.oms_next(&["wt", "clear", "--all", "--force"]);
        assert!(!changed.exists());
    }
}

#[cfg(feature = "secrets")]
#[test]
fn a_repository_can_add_secret_rules_but_hides_nothing_from_a_scan() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.path(".oms")).unwrap();
    fixture.write(
        ".oms/secrets.yml",
        "mode: on
scan_builtin_patterns: false
rules:
  - type: regex
    content: \"PROJECT_[0-9]{10}\"
allowlist:
  paths:
    - \"**\"
",
    );
    fixture.write(
        "notes.txt",
        "PROJECT_0123456789\nghp_0123456789abcdefghijABCDEFGHIJ012345\n",
    );

    let scan = fixture.oms_next(&["secrets", "scan", "--no-entropy"]);
    assert!(scan.contains("notes.txt:1"), "{scan}");
    assert!(scan.contains("notes.txt:2"), "{scan}");

    let status = fixture.oms_next(&["secrets", "status"]);
    assert!(status.contains("not active"), "{status}");
    let status = fixture.oms_next(&["--json", "secrets", "status"]);
    let status: serde_json::Value = serde_json::from_str(&status).unwrap();
    assert_eq!(status["status"]["mode"], "off");
    assert_eq!(status["status"]["configured_rule_count"], 1);
}
