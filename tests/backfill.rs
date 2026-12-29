//! End-to-end tests for backfilling: small requests running ahead of a large
//! one that waits, when they cannot delay it (Linux only, for `/proc/locks`).
//!
//! The numbers come from the case it was asked for: a pool of 30, a holder of
//! 24 and a request for 22 at the head of the queue, which leaves 6 to spare.
//! What can be spared in general is unit-tested in `src/backfill.rs`.
#![cfg(target_os = "linux")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command as ProcCommand, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use assert_fs::TempDir;
use assert2::{assert, check};
use serde_json::Value;

/// Long enough for a request that can be let in to be, on a loaded machine.
const PATIENT: &str = "10";
/// Many of the 20 ms polls a request makes: one that is refused was refused by each.
const BRIEF: &str = "1";

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_flock")
}

struct Pool {
    dir: TempDir,
    size: usize,
}

impl Pool {
    fn new(size: usize) -> Self {
        Pool {
            dir: TempDir::new().unwrap(),
            size,
        }
    }

    fn lock(&self) -> PathBuf {
        self.dir.path().join("lock")
    }

    fn command(&self, tokens: usize, args: &[&str], command: &[&str]) -> ProcCommand {
        let mut cmd = ProcCommand::new(bin());
        cmd.args(["--tokens", &tokens.to_string()])
            .args(["--pool", &self.size.to_string()])
            .args(args)
            .arg(self.lock())
            .args(command);
        cmd
    }

    /// Hold `tokens` until dropped.
    fn hold(&self, tokens: usize) -> Bg {
        let bg = Bg::spawn(self.command(tokens, &[], &["sleep", "60"]));
        self.status_when(|r| holds(r, bg.pid(), tokens));
        bg
    }

    /// Ask for `tokens`, which do not fit, as the head of the queue; then
    /// `served` exists once it runs.
    fn head(&self, tokens: usize) -> Bg {
        let served = self.served();
        let bg = Bg::spawn(self.command(tokens, &[], &["touch", served.to_str().unwrap()]));
        self.status_when(|r| r["allocating"]["pid"] == bg.pid());
        bg
    }

    fn served(&self) -> PathBuf {
        self.dir.path().join("served")
    }

    /// Whether a request for `tokens` gets to run within `wait` seconds.
    fn runs(&self, tokens: usize, wait: &str) -> bool {
        let status = self.command(tokens, &["-w", wait], &["true"]).status();
        status.unwrap().success()
    }

    fn status(&self) -> Option<Value> {
        let out = ProcCommand::new(bin())
            .args(["--status", "--json", "--sample", "0"])
            .arg(self.lock())
            .output()
            .unwrap();
        serde_json::from_slice(&out.stdout).ok()
    }

    fn status_when(&self, pred: impl Fn(&Value) -> bool) {
        wait_until(|| self.status().is_some_and(|r| pred(&r)));
    }
}

fn holds(report: &Value, pid: u32, tokens: usize) -> bool {
    let holders = report["holders"].as_array().unwrap();
    holders
        .iter()
        .any(|h| h["pid"] == pid && h["tokens"] == tokens)
}

fn wait_until(pred: impl Fn() -> bool) {
    let start = Instant::now();
    while !pred() {
        assert!(start.elapsed() < Duration::from_secs(10), "never happened");
        thread::sleep(Duration::from_millis(20));
    }
}

/// A background process in its own process group, SIGKILLed (group and all) on drop.
struct Bg(Child);

impl Bg {
    fn spawn(mut cmd: ProcCommand) -> Self {
        use std::os::unix::process::CommandExt as _;
        cmd.stdout(Stdio::null()).process_group(0);
        Bg(cmd.spawn().unwrap())
    }

    fn pid(&self) -> u32 {
        self.0.id()
    }
}

impl Drop for Bg {
    fn drop(&mut self) {
        // SAFETY: killpg takes no pointers. The child is reaped only just below,
        // so its pid is still its own.
        unsafe {
            libc::killpg(self.0.id() as libc::pid_t, libc::SIGKILL);
        }
        let _ = self.0.wait();
    }
}

#[test]
fn a_small_request_runs_in_the_slots_the_head_cannot_use() {
    let pool = Pool::new(30);
    let big = pool.hold(24);
    let _head = pool.head(22);

    check!(!pool.runs(7, BRIEF), "only 6 are free");
    let small = pool.hold(6);
    check!(!pool.runs(1, BRIEF), "nothing is left to spare");
    check!(!pool.served().exists());
    // The head fits as soon as the 24 end, with the small one still running.
    drop(big);
    wait_until(|| pool.served().exists());
    check!(holds(&pool.status().unwrap(), small.pid(), 6));
}

#[test]
fn a_queued_request_let_in_ahead_no_longer_counts_as_waiting() {
    let pool = Pool::new(30);
    let _big = pool.hold(24);
    let _head = pool.head(22);
    let first = pool.hold(6);
    let queued = Bg::spawn(pool.command(6, &[], &["sleep", "60"]));
    let waits = |r: &Value| {
        let waiters = r["waiters"].as_array().unwrap();
        waiters.iter().any(|w| w["pid"] == queued.pid())
    };
    pool.status_when(|r| waits(r));

    drop(first);
    pool.status_when(|r| holds(r, queued.pid(), 6));
    check!(!waits(&pool.status().unwrap()));
}

#[test]
fn slots_given_back_are_spared_again() {
    let pool = Pool::new(30);
    let _big = pool.hold(24);
    let _head = pool.head(22);
    for _ in 0..3 {
        check!(pool.runs(6, PATIENT));
    }
    check!(!pool.served().exists());
}

#[test]
fn a_head_that_needs_every_free_slot_lets_nobody_past() {
    // When the 20 end there are exactly 26, whether or not the 4 have ended.
    let pool = Pool::new(30);
    let first = pool.hold(20);
    let _second = pool.hold(4);
    let _head = pool.head(26);
    check!(!pool.runs(1, BRIEF));
    drop(first);
    wait_until(|| pool.served().exists());
}

#[test]
fn a_waiting_writer_lets_nobody_past() {
    let pool = Pool::new(30);
    let _big = pool.hold(24);
    let _writer = Bg::spawn(pool.command(30, &[], &["true"]));
    pool.status_when(|r| !r["waiters"].as_array().unwrap().is_empty());
    check!(!pool.runs(1, BRIEF));
}

#[test]
fn a_descriptor_mode_request_runs_ahead_too() {
    let pool = Pool::new(8);
    let _big = pool.hold(6);
    let _head = pool.head(5);
    // Slot fds 3-9 and 0, so every one is a single digit for dash.
    let lock = pool.lock();
    let lock = lock.display();
    let slots: String = (3..=9)
        .chain([0])
        .enumerate()
        .map(|(i, fd)| format!(" {fd}<>\"{lock}.slots/0{i}\""))
        .collect();
    let script = format!(
        "exec 1<>\"{lock}\"\nexec{slots}\n\
         \"{}\" --tokens 2 --pool 8 -w {PATIENT} --lock-fd 1 --slot-fds 3,4,5,6,7,8,9,0 \"{lock}\" >&2",
        bin()
    );
    let status = ProcCommand::new("sh")
        .args(["-c", &script])
        .status()
        .unwrap();
    check!(status.success());
    check!(!pool.served().exists());
}

#[test]
fn an_offer_from_anyone_but_the_head_is_ignored() {
    let pool = Pool::new(8);
    let _holder = pool.hold(2);
    // An older flock at the head: it holds the allocator and offers nothing,
    // while a dead head's offer of free slots is still in the file.
    let alloc = suffixed(&pool.lock(), ".alloc");
    let _old = Bg::spawn({
        let mut cmd = ProcCommand::new(bin());
        cmd.arg(&alloc).args(["sleep", "60"]);
        cmd
    });
    wait_until(|| {
        let probe = ProcCommand::new(bin())
            .arg("-n")
            .arg(&alloc)
            .arg("true")
            .status();
        !probe.unwrap().success()
    });
    fs::write(
        suffixed(&pool.lock(), ".backfill"),
        format!("{} 4 5 6 7 end\n", u32::MAX / 4),
    )
    .unwrap();
    check!(!pool.runs(2, BRIEF));
}

#[test]
fn a_killed_head_leaves_the_pool_usable() {
    let pool = Pool::new(30);
    let _big = pool.hold(24);
    drop(pool.head(22));
    check!(pool.runs(6, PATIENT));
}

fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}
