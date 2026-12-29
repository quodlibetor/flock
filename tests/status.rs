//! End-to-end tests for `flock --status`: real holders and waiters on a temp
//! pool, and the report it gives of them.
//!
//! - a wrap-mode holder is the `flock` process; a descriptor-mode holder is
//!   the caller whose descriptors carry the locks, not the `flock` that took them;
//! - a holder that sleeps past `--idle-after` is flagged and the exit code says
//!   so, and one burning CPU is not, nor one whose slots' CPUs run the work of
//!   a process outside its tree;
//! - a reader short of tokens is reported as allocating, with what it has and
//!   wants, and readers queued behind it as waiting on `.alloc`;
//! - a plain exclusive holder holds the whole pool, and `--status` answers
//!   while it does;
//! - `--status` creates nothing.
#![cfg(target_os = "linux")]

use std::path::Path;
use std::process::{Child, Command as ProcCommand, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use assert_fs::TempDir;
use assert_fs::prelude::*;
use assert2::{assert, check};
use serde_json::Value;

const EXIT_IDLE_HOLDER: i32 = 3;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_flock")
}

/// A background process in its own process group, SIGKILLed (group and all) on drop.
struct Bg(Option<Child>);

impl Bg {
    fn spawn(mut cmd: ProcCommand) -> Self {
        use std::os::unix::process::CommandExt as _;
        cmd.stdout(Stdio::null()).process_group(0);
        Bg(Some(cmd.spawn().expect("spawn")))
    }

    /// `flock [args] <lock> <command...>`.
    fn flock(lock: &Path, args: &[&str], command: &[&str]) -> Self {
        let mut cmd = ProcCommand::new(bin());
        cmd.args(args).arg(lock).args(command);
        Bg::spawn(cmd)
    }

    fn pid(&self) -> i64 {
        i64::from(self.0.as_ref().expect("alive").id())
    }
}

impl Drop for Bg {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            // SAFETY: killpg takes no pointers; ESRCH for a gone group is ignored.
            unsafe {
                libc::killpg(child.id() as libc::pid_t, libc::SIGKILL);
            }
            let _ = child.wait();
        }
    }
}

/// Run `flock --status --json <lock> [args]`: its exit code and parsed report,
/// or None when it printed none (the holder has not made the lockfile yet).
fn try_status(lock: &Path, args: &[&str]) -> Option<(i32, Value)> {
    let out = ProcCommand::new(bin())
        .args(["--status", "--json"])
        .arg(lock)
        .args(args)
        .output()
        .expect("run --status");
    let report = serde_json::from_slice(&out.stdout).ok()?;
    Some((out.status.code().expect("exited"), report))
}

fn status(lock: &Path, args: &[&str]) -> (i32, Value) {
    try_status(lock, args).expect("--status printed a report")
}

/// Poll `--status --sample 0` until `pred` holds of its report, which it returns.
fn status_when(lock: &Path, pred: impl Fn(&Value) -> bool) -> Value {
    let start = Instant::now();
    loop {
        let report = try_status(lock, &["--sample", "0"]).map(|(_, r)| r);
        if let Some(report) = report.filter(|r| pred(r)) {
            return report;
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "status never matched"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

/// The report's (pool, held, free).
fn counts(report: &Value) -> (u64, u64, u64) {
    let n = |k: &str| report[k].as_u64().expect(k);
    (n("pool"), n("held"), n("free"))
}

fn holders(report: &Value) -> &Vec<Value> {
    report["holders"].as_array().expect("holders")
}

/// `pid` holds tokens (or the whole pool) in the report.
fn held_by(report: &Value, pid: i64) -> bool {
    holders(report).iter().any(|h| h["pid"] == pid)
}

#[test]
fn a_wrap_holder_is_the_flock_process_with_its_tokens() {
    let dir = TempDir::new().unwrap();
    let lock = dir.child("lock");
    let holder = Bg::flock(
        lock.path(),
        &["--tokens", "2", "--pool", "4"],
        &["sleep", "30"],
    );
    let report = status_when(lock.path(), |r| held_by(r, holder.pid()));

    let h = &holders(&report)[0];
    check!(h["tokens"] == 2);
    check!(h["whole_pool"] == false);
    check!(h["cpu_share"].is_null(), "--sample 0 samples nothing");
    check!(h["idle"] == false, "no sample, no idle verdict");
    check!(counts(&report) == (4, 2, 2));
}

#[test]
fn a_descriptor_holder_is_the_caller_not_the_flock_that_took_it() {
    let dir = TempDir::new().unwrap();
    let lock = dir.child("lock");
    let lock_path = lock.path().display();
    // The caller opens the lockfile and four slots, has flock lock one of them
    // on its descriptors, and holds them in a sleep after flock has exited.
    let script = format!(
        r#"exec 9<>"{lock_path}"
mkdir -p "{lock_path}.slots"
exec 3<>"{lock_path}.slots/00" 4<>"{lock_path}.slots/01" 5<>"{lock_path}.slots/02" 6<>"{lock_path}.slots/03"
"{bin}" --tokens 1 --pool 4 --lock-fd 9 --slot-fds 3-6 "{lock_path}" || exit 3
sleep 30"#,
        bin = bin()
    );
    let mut cmd = ProcCommand::new("sh");
    cmd.args(["-c", &script]);
    let caller = Bg::spawn(cmd);

    let report = status_when(lock.path(), |r| {
        holders(r)
            .iter()
            .any(|h| h["pid"] == caller.pid() && h["tokens"] == 1)
    });
    check!(holders(&report).len() == 1, "{report:#}");
}

#[test]
fn a_holder_idle_past_idle_after_is_flagged_and_sets_the_exit_code() {
    let dir = TempDir::new().unwrap();
    let lock = dir.child("lock");
    // The whole pool: a holder of slots is also credited with whatever the rest
    // of the machine, other tests included, runs confined to those CPUs.
    let holder = Bg::flock(
        lock.path(),
        &["--tokens", "4", "--pool", "4"],
        &["sleep", "30"],
    );
    status_when(lock.path(), |r| held_by(r, holder.pid()));

    let (code, report) = status(lock.path(), &["--sample", "0.3", "--idle-after", "0"]);
    check!(code == EXIT_IDLE_HOLDER);
    check!(holders(&report)[0]["idle"] == true);

    // Not up long enough: the same quiet holder is not flagged.
    let (code, report) = status(lock.path(), &["--sample", "0.3", "--idle-after", "3600"]);
    check!(code == 0);
    check!(holders(&report)[0]["idle"] == false);

    let text = ProcCommand::new(bin())
        .args(["--status", "--sample", "0.3", "--idle-after", "0"])
        .arg(lock.path())
        .output()
        .unwrap();
    let text = String::from_utf8(text.stdout).unwrap();
    check!(
        text.contains(&format!("pid {}  the whole pool", holder.pid())),
        "{text}"
    );
    check!(text.contains("IDLE"), "{text}");
}

#[test]
fn a_holder_using_cpu_is_not_flagged() {
    let dir = TempDir::new().unwrap();
    let lock = dir.child("lock");
    let holder = Bg::flock(
        lock.path(),
        &["--tokens", "1", "--pool", "4"],
        &["sh", "-c", "while :; do :; done"],
    );
    status_when(lock.path(), |r| held_by(r, holder.pid()));

    let (code, report) = status(lock.path(), &["--sample", "0.3", "--idle-after", "0"]);
    check!(code == 0);
    let h = &holders(&report)[0];
    check!(h["idle"] == false);
    // The spinning shell is the holder's child: its tree's CPU counts.
    check!(h["cpu_share"].as_f64().unwrap() > 0.5, "{h}");
}

#[test]
fn a_holder_is_credited_with_work_confined_to_its_cpus_outside_its_tree() {
    let dir = TempDir::new().unwrap();
    let lock = dir.child("lock");
    let holder = Bg::flock(
        lock.path(),
        &["--tokens", "1", "--pool", "4"],
        &["sleep", "30"],
    );
    status_when(lock.path(), |r| held_by(r, holder.pid()));

    // Slot 0 is the first online CPU; the spinner is this test's child, not the holder's.
    let online = std::fs::read_to_string("/sys/devices/system/cpu/online").unwrap();
    let first = online.split(['-', ',', '\n']).next().unwrap();
    let mut spin = ProcCommand::new("taskset");
    spin.args(["-c", first, "sh", "-c", "while :; do :; done"]);
    let _spinner = Bg::spawn(spin);
    thread::sleep(Duration::from_millis(200));

    let (code, report) = status(lock.path(), &["--sample", "0.5", "--idle-after", "0"]);
    check!(code == 0, "{report:#}");
    check!(holders(&report)[0]["idle"] == false, "{report:#}");
}

#[test]
fn a_reader_short_of_tokens_is_allocating_and_the_rest_wait_on_alloc() {
    let dir = TempDir::new().unwrap();
    let lock = dir.child("lock");
    // `short` fits exactly when the 2 end, so it can let nobody past.
    let [_two, _one] = ["2", "1"].map(|tokens| {
        let holder = Bg::flock(
            lock.path(),
            &["--tokens", tokens, "--pool", "4"],
            &["sleep", "30"],
        );
        status_when(lock.path(), |r| held_by(r, holder.pid()));
        holder
    });
    let short = Bg::flock(lock.path(), &["--tokens", "3", "--pool", "4"], &["true"]);
    // Queue the next reader only once `short` holds the allocator, or it may
    // get there first, take the free slot and finish.
    status_when(lock.path(), |r| r["allocating"]["pid"] == short.pid());
    let queued = Bg::flock(lock.path(), &["--tokens", "1", "--pool", "4"], &["true"]);

    let report = status_when(lock.path(), |r| {
        r["allocating"]["pid"] == short.pid()
            && r["waiters"]
                .as_array()
                .unwrap()
                .iter()
                .any(|w| w["pid"] == queued.pid())
    });
    let allocating = &report["allocating"];
    check!(allocating["has"] == 1);
    check!(allocating["wants"] == 3);
    let waiter = report["waiters"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["pid"] == queued.pid())
        .unwrap();
    check!(waiter["on"] == ".alloc");
    check!(waiter["wants"] == 1);
    check!(
        holders(&report).len() == 2,
        "the allocating reader is not a holder"
    );
    check!(counts(&report) == (4, 4, 0));
}

#[test]
fn a_plain_exclusive_holder_holds_the_whole_pool_and_status_still_answers() {
    let dir = TempDir::new().unwrap();
    let lock = dir.child("lock");
    for slot in ["00", "01", "02", "03"] {
        dir.child(format!("lock.slots/{slot}")).touch().unwrap();
    }
    let legacy = Bg::flock(lock.path(), &[], &["sleep", "30"]);

    let report = status_when(lock.path(), |r| held_by(r, legacy.pid()));
    let h = &holders(&report)[0];
    check!(h["whole_pool"] == true);
    check!(counts(&report) == (4, 4, 0));
}

#[test]
fn status_creates_nothing() {
    let dir = TempDir::new().unwrap();
    let lock = dir.child("lock");
    let out = ProcCommand::new(bin())
        .arg("--status")
        .arg(lock.path())
        .output()
        .unwrap();
    check!(!out.status.success());
    check!(String::from_utf8_lossy(&out.stderr).contains("no lockfile"));
    check!(std::fs::read_dir(dir.path()).unwrap().count() == 0);
}

#[test]
fn status_refuses_a_command() {
    let dir = TempDir::new().unwrap();
    let lock = dir.child("lock");
    lock.touch().unwrap();
    let out = ProcCommand::new(bin())
        .arg("--status")
        .arg(lock.path())
        .arg("true")
        .output()
        .unwrap();
    check!(!out.status.success());
    check!(String::from_utf8_lossy(&out.stderr).contains("no command"));
}
