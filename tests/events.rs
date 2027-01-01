//! End-to-end tests for `--event-log`: what a real `flock` writes, and that the
//! log never gets in the way of the lock.

use std::path::Path;
use std::process::{Command as ProcCommand, Output, Stdio};

use assert_fs::TempDir;
use assert_fs::prelude::*;
use assert2::check;
use serde_json::Value;

fn flock(dir: &TempDir) -> ProcCommand {
    let mut cmd = ProcCommand::new(env!("CARGO_BIN_EXE_flock"));
    cmd.env("FLOCK_EVENT_LOG", dir.child("log").path());
    cmd
}

fn events(dir: &TempDir) -> Vec<Value> {
    std::fs::read_to_string(dir.child("log").path())
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn names(events: &[Value]) -> Vec<&str> {
    events
        .iter()
        .map(|e| e["event"].as_str().unwrap())
        .collect()
}

fn run(cmd: &mut ProcCommand) -> Output {
    cmd.output().unwrap()
}

#[test]
fn a_wrapped_run_logs_each_step_with_who_asked_and_for_what() {
    let dir = TempDir::new().unwrap();
    let lock = dir.child("lock");
    let out = run(flock(&dir)
        .args(["--tokens", "2", "--pool", "4", "--label", "UNIT:x"])
        .arg(lock.path())
        .args(["sh", "-c", "sleep 0.3; exit 7"]));
    check!(out.status.code() == Some(7));

    let events = events(&dir);
    check!(names(&events) == ["requested", "acquired", "released"]);
    for e in &events {
        check!(e["id"] == events[0]["id"]);
        check!(e["flock_version"] == env!("CARGO_PKG_VERSION"));
        check!(e["lockfile"] == lock.path().to_str().unwrap());
        check!(e["label"] == "UNIT:x");
        check!(e["mode"] == "wrap");
        check!(e["tokens"] == 2);
        check!(e["pool"] == 4);
        check!(e["ppid"] == std::process::id());
    }
    check!(events[1]["held"] == 2);
    check!(events[2]["exit_code"] == 7);
    check!(events[2]["held_ms"].as_u64().unwrap() >= 300);
}

#[test]
fn a_plain_lock_has_no_tokens() {
    let dir = TempDir::new().unwrap();
    run(flock(&dir).arg(dir.child("lock").path()).arg("true"));
    let events = events(&dir);
    check!(names(&events) == ["requested", "acquired", "released"]);
    check!(events[1]["held"].is_null());
    check!(events[1]["tokens"].is_null());
}

#[test]
fn a_refusal_says_how_long_it_waited() {
    for weight in [&[][..], &["--tokens", "3", "--pool", "4"]] {
        let dir = TempDir::new().unwrap();
        let lock = dir.child("lock");
        // The holder asks from inside: its child is refused while it holds.
        run(ProcCommand::new(env!("CARGO_BIN_EXE_flock"))
            .args(weight)
            .arg(lock.path())
            .arg(env!("CARGO_BIN_EXE_flock"))
            .args(["-w", "0.3", "--event-log"])
            .arg(dir.child("log").path())
            .args(weight)
            .arg(lock.path())
            .arg("true"));
        let events = events(&dir);
        check!(names(&events) == ["requested", "refused"]);
        check!(events[1]["waited_ms"].as_u64().unwrap() >= 300);
    }
}

/// The release belongs to the caller, so the log ends at `acquired`.
#[cfg(target_os = "linux")]
#[test]
fn a_descriptor_run_names_its_file_and_logs_no_release() {
    let dir = TempDir::new().unwrap();
    let lock = dir.child("lock");
    let script = r#"exec 9>>"$1"; "$2" --label FD 9"#;
    let out = run(ProcCommand::new("sh")
        .args(["-c", script, "sh"])
        .arg(lock.path())
        .arg(env!("CARGO_BIN_EXE_flock"))
        .env("FLOCK_EVENT_LOG", dir.child("log").path()));
    check!(out.status.success());
    let events = events(&dir);
    check!(names(&events) == ["requested", "acquired"]);
    check!(events[1]["mode"] == "fd");
    check!(events[1]["lockfile"] == lock.path().to_str().unwrap());
}

/// On inherited descriptors, the caller's stdout protocol stays as it is.
#[cfg(unix)]
#[test]
fn a_weighted_descriptor_run_logs_the_tokens_it_holds() {
    let dir = TempDir::new().unwrap();
    let lock = dir.child("lock");
    let script = r#"mkdir "$1.slots"; exec 3>>"$1" 4>>"$1.slots/00" 5>>"$1.slots/01"
        "$2" --tokens 1 --pool 2 --lock-fd 3 --slot-fds 4-5 "$1""#;
    let out = run(ProcCommand::new("sh")
        .args(["-c", script, "sh"])
        .arg(lock.path())
        .arg(env!("CARGO_BIN_EXE_flock"))
        .env("FLOCK_EVENT_LOG", dir.child("log").path()));
    check!(String::from_utf8_lossy(&out.stdout).lines().count() == 1);
    let events = events(&dir);
    check!(names(&events) == ["requested", "acquired"]);
    check!(events[1]["held"] == 1);
}

#[test]
fn a_log_that_cannot_be_written_is_said_once_and_changes_nothing() {
    let dir = TempDir::new().unwrap();
    let out = run(ProcCommand::new(env!("CARGO_BIN_EXE_flock"))
        .env("FLOCK_EVENT_LOG", dir.child("no/such/dir").path())
        .arg(dir.child("lock").path())
        .args(["sh", "-c", "echo ran; exit 5"]));
    check!(out.status.code() == Some(5));
    check!(String::from_utf8_lossy(&out.stdout) == "ran\n");
    let stderr = String::from_utf8_lossy(&out.stderr);
    check!(stderr.matches("flock: event log").count() == 1, "{stderr}");
}

/// A variable exported for every `flock` on the machine must not break the
/// forms that lock nothing.
#[cfg(target_os = "linux")]
#[test]
fn status_ignores_the_variable() {
    let dir = TempDir::new().unwrap();
    let lock = dir.child("lock");
    lock.touch().unwrap();
    let out = run(flock(&dir)
        .args(["--status", "--sample", "0"])
        .arg(lock.path()));
    check!(out.status.success());
    check!(!Path::new(dir.child("log").path()).exists());
}

#[test]
fn lines_of_concurrent_runs_do_not_mix() {
    const RUNS: usize = 24;
    let dir = TempDir::new().unwrap();
    let children: Vec<_> = (0..RUNS)
        .map(|i| {
            flock(&dir)
                .arg(dir.child(format!("lock{i}")).path())
                .arg("true")
                .stdin(Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect();
    for mut child in children {
        check!(child.wait().unwrap().success());
    }
    check!(events(&dir).len() == RUNS * 3);
}
