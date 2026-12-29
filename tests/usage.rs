//! End-to-end tests for the weight warnings: a real command on a temp pool, and
//! what `flock` says when it exits.
//!
//! - a command that sleeps on many CPUs is named with its label, and its exit
//!   code still passes through;
//! - no warning with `--no-usage-warning`, before `--usage-warning-after`, or
//!   without `--cpus`, where a token is not a CPU;
//! - a command with more busy threads than CPUs is told that it stalled;
//! - `--watch` gives a holder that `flock` does not wrap the same verdict, when
//!   its stdin ends or the holder does, and never holds the holder's locks.
//!
//! The verdicts themselves (percentile, spare CPUs, a crowded machine, whom to
//! blame for a stall) are unit-tested in `src/usage.rs`.
#![cfg(target_os = "linux")]

use std::path::PathBuf;
use std::process::{Child, Command as ProcCommand, Output, Stdio};
use std::time::Duration;

use assert_fs::TempDir;
use assert_fs::prelude::*;
use assert2::check;

const WARNING: &str = "flock: warning:";

/// `--tokens` and `--pool` for a confined run with CPUs to spare; None on a
/// machine too small for the warning to apply.
fn weight() -> Option<(String, String)> {
    let cpus = std::fs::read_to_string("/proc/stat")
        .unwrap()
        .lines()
        .filter(|l| l.starts_with("cpu") && !l.starts_with("cpu "))
        .count();
    if cpus < 6 {
        eprintln!("skipped: {cpus} CPUs leave fewer than 4 to spare");
        return None;
    }
    Some(((cpus - 1).to_string(), cpus.to_string()))
}

/// For `--usage-cpu-times`: a machine nobody else uses, whatever the real one
/// is doing, pinned to these CPUs or not.
fn empty_machine(dir: &TempDir) -> PathBuf {
    let times = dir.child("stat");
    times
        .write_str(&std::fs::read_to_string("/proc/stat").unwrap())
        .unwrap();
    times.path().to_owned()
}

/// Hold the tokens over a sleep that exits 7.
fn sleeper(args: &[&str], (tokens, pool): &(String, String)) -> Output {
    let dir = TempDir::new().unwrap();
    let mut cmd = ProcCommand::new(env!("CARGO_BIN_EXE_flock"));
    cmd.args(["--tokens", tokens, "--pool", pool, "--label", "SLEEPER"])
        .args(args);
    if args.contains(&"--cpus") {
        cmd.arg("--usage-cpu-times").arg(empty_machine(&dir));
    }
    cmd.arg(dir.child("lock").path())
        .args(["sh", "-c", "sleep 2.5; exit 7"])
        .output()
        .unwrap()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn a_run_that_did_not_need_its_tokens_is_told_so() {
    let Some(weight) = weight() else { return };
    let out = sleeper(&["--cpus", "--usage-warning-after", "1"], &weight);
    check!(out.status.code() == Some(7));
    let err = stderr(&out);
    check!(err.contains(WARNING), "{err}");
    check!(
        err.contains(&format!("SLEEPER held {} CPUs", weight.0)),
        "{err}"
    );
}

#[test]
fn a_run_is_not_judged_when_it_asks_not_to_be_or_was_short_or_not_confined() {
    let Some(weight) = weight() else { return };
    let quiet: [&[&str]; 3] = [
        &["--cpus", "--usage-warning-after", "1", "--no-usage-warning"],
        &["--cpus"],
        &[],
    ];
    for args in quiet {
        let err = stderr(&sleeper(args, &weight));
        check!(!err.contains(WARNING), "{args:?}: {err}");
    }
}

/// Six loops on one CPU. A crowded machine only makes them wait longer.
#[test]
fn a_run_with_more_busy_threads_than_cpus_is_told_it_stalled() {
    let Some((_, pool)) = weight() else { return };
    let dir = TempDir::new().unwrap();
    let out = ProcCommand::new(env!("CARGO_BIN_EXE_flock"))
        .args(["--cpus", "--tokens", "1", "--pool", &pool])
        .args(["--usage-warning-after", "1", "--label", "SPINNER"])
        .arg("--usage-cpu-times")
        .arg(empty_machine(&dir))
        .arg(dir.child("lock").path())
        .args(["sh", "-c"])
        .arg("for i in 1 2 3 4 5 6; do timeout 4 sh -c 'while :; do :; done' & done; wait; exit 7")
        .output()
        .unwrap();
    check!(out.status.code() == Some(7));
    let err = stderr(&out);
    check!(err.contains("SPINNER kept stalling"), "{err}");
}

/// Killed when the test ends, however it ends.
struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn holder() -> Killed {
    Killed(ProcCommand::new("sleep").arg("60").spawn().unwrap())
}

/// `flock --watch` over `holder`, as if it held all but one CPU of an otherwise
/// empty machine. Its stdin is a pipe this test holds.
fn watch(holder: &Killed, dir: &TempDir, (tokens, _): &(String, String)) -> Child {
    let last: usize = tokens.parse::<usize>().unwrap() - 1;
    ProcCommand::new(env!("CARGO_BIN_EXE_flock"))
        .args(["--watch", &format!("0-{last}"), "--label", "WATCHED"])
        .args(["--usage-warning-after", "1", "--usage-cpu-times"])
        .arg(empty_machine(dir))
        .arg(holder.0.id().to_string())
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

#[test]
fn a_watched_holder_is_judged_when_the_watchers_stdin_ends() {
    let Some(weight) = weight() else { return };
    let (holder, dir) = (holder(), TempDir::new().unwrap());
    let mut watcher = watch(&holder, &dir, &weight);
    std::thread::sleep(Duration::from_millis(2500));
    check!(watcher.try_wait().unwrap() == None, "it watches until told");
    let out = watcher.wait_with_output().unwrap(); // closes its stdin first
    check!(out.status.success());
    let err = stderr(&out);
    check!(
        err.contains(&format!("WATCHED held {} CPUs", weight.0)),
        "{err}"
    );
}

#[test]
fn a_watcher_ends_with_the_holder_even_if_its_stdin_does_not() {
    let Some(weight) = weight() else { return };
    let (mut holder, dir) = (holder(), TempDir::new().unwrap());
    let mut watcher = watch(&holder, &dir, &weight);
    let stdin = watcher.stdin.take();
    std::thread::sleep(Duration::from_millis(2500));
    holder.0.kill().unwrap(); // and not reaped: a zombie has ended too
    let out = watcher.wait_with_output().unwrap();
    drop(stdin);
    check!(stderr(&out).contains("WATCHED held"));
}

/// A shell hands its lock descriptors to the watcher it starts. Once the shell
/// is gone the lock must be free, though the watcher still runs.
#[test]
fn a_watcher_does_not_hold_the_locks_it_inherits() {
    let (holder, dir) = (holder(), TempDir::new().unwrap());
    let lock = dir.child("lock");
    let flock = env!("CARGO_BIN_EXE_flock");
    let mut watcher = ProcCommand::new("sh")
        .args(["-c", r#"exec 9>"$1"; "$0" 9 && exec "$0" --watch 0 "$2""#])
        .arg(flock)
        .arg(lock.path())
        .arg(holder.0.id().to_string())
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    // The shell became the watcher, so its open descriptor 9 was the only one.
    std::thread::sleep(Duration::from_millis(500));
    let free = ProcCommand::new(flock)
        .args(["-w", "10"])
        .arg(lock.path())
        .arg("true")
        .status()
        .unwrap();
    check!(free.success());
    check!(watcher.try_wait().unwrap() == None);
    drop(watcher.stdin.take());
    check!(watcher.wait().unwrap().success());
}

/// Each would otherwise be accepted and do nothing.
#[test]
fn a_watcher_refuses_the_flags_it_has_no_use_for() {
    let useless: [&[&str]; 4] = [
        &["--no-usage-warning"],
        &["--cores"],
        &["--lock-fd", "5"],
        &["--json"],
    ];
    for flags in useless {
        let out = ProcCommand::new(env!("CARGO_BIN_EXE_flock"))
            .args(["--watch", "0"])
            .args(flags)
            .arg(std::process::id().to_string())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        check!(out.status.code() == Some(2), "{flags:?}: {}", stderr(&out));
    }
}
