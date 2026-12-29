//! End-to-end tests for the unneeded-tokens warning: a real command on a temp
//! pool, and what `flock` says when it exits.
//!
//! - a command that sleeps on many CPUs is named with its label, and its exit
//!   code still passes through;
//! - no warning with `--no-usage-warning`, before `--usage-warning-after`, or
//!   without `--cpus`, where a token is not a CPU.
//!
//! The verdict itself (percentile, spare CPUs, a crowded machine) is unit-tested
//! in `src/usage.rs`.
#![cfg(target_os = "linux")]

use std::process::{Command as ProcCommand, Output};

use assert_fs::TempDir;
use assert_fs::prelude::*;
use assert2::check;

const WARNING: &str = "flock: warning:";

/// `--tokens` and `--pool` for a confined run with CPUs to spare; None on a
/// machine too small for the warning to apply.
///
/// Eight CPUs at most: a run is credited with whatever is confined within its
/// CPUs, so holding most of a machine would take in the other work pinned there.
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
    Some(((cpus - 1).min(8).to_string(), cpus.to_string()))
}

/// Hold the tokens over a sleep that exits 7, on a machine that is never
/// crowded: the CPU times it reads are a snapshot.
fn sleeper(args: &[&str], (tokens, pool): &(String, String)) -> Output {
    let dir = TempDir::new().unwrap();
    let times = dir.child("stat");
    times
        .write_str(&std::fs::read_to_string("/proc/stat").unwrap())
        .unwrap();
    let mut cmd = ProcCommand::new(env!("CARGO_BIN_EXE_flock"));
    cmd.args(["--tokens", tokens, "--pool", pool, "--label", "SLEEPER"])
        .args(args);
    if args.contains(&"--cpus") {
        cmd.arg("--usage-cpu-times").arg(times.path());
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
