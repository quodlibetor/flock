//! End-to-end tests for `--cpus`: a token is a CPU (Linux only).
//!
//! - `a_reader_runs_on_its_slots_cpus_disjoint_from_the_next`: a wrap reader's
//!   command runs confined to the CPUs of the slots it holds, and a second
//!   reader beside it gets the next, disjoint CPUs.
//! - `a_writer_is_not_confined`: a full-pool writer runs on whatever the caller
//!   could.
//! - `without_the_flag_nothing_is_confined`: plain weighted mode is unchanged.
//! - `descriptor_mode_prints_the_cpus_for_the_caller`: the fd form prints the
//!   held slots' CPUs on a second line, and nothing extra without the flag.
//! - `a_cores_reader_never_shares_a_core_with_another_holder`: with `--cores`, a
//!   reader beside a one-CPU holder skips that CPU's core and takes a whole free
//!   one (on an SMT machine; elsewhere it says it skipped).
//! - `a_cores_reader_rounds_its_tokens_up_to_whole_cores`: an odd weight takes
//!   every sibling of each CPU it gets.
//! - `cores_needs_cpus`: `--cores` is refused without `--cpus`.
#![cfg(target_os = "linux")]

use std::fs;
use std::path::Path;
use std::process::{Child, Command as ProcCommand, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use assert_fs::TempDir;
use assert_fs::prelude::*;
use assert2::check;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_flock")
}

/// The machine's online CPUs, expanded from `/sys/devices/system/cpu/online`.
fn online() -> Vec<usize> {
    parse_cpulist(&fs::read_to_string("/sys/devices/system/cpu/online").unwrap())
}

/// The kernel's cpulist form of sorted CPUs, as /proc/<pid>/status prints it.
fn cpulist(cpus: &[usize]) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut i = 0;
    while i < cpus.len() {
        let start = cpus[i];
        while i + 1 < cpus.len() && cpus[i + 1] == cpus[i] + 1 {
            i += 1;
        }
        parts.push(if start == cpus[i] {
            start.to_string()
        } else {
            format!("{start}-{}", cpus[i])
        });
        i += 1;
    }
    parts.join(",")
}

/// The CPUs this test process may run on, as the kernel lists them.
fn own_cpus() -> String {
    allowed_of(&fs::read_to_string("/proc/self/status").unwrap())
}

fn allowed_of(status: &str) -> String {
    status
        .lines()
        .find_map(|l| l.strip_prefix("Cpus_allowed_list:"))
        .unwrap()
        .trim()
        .to_string()
}

/// Wait for `path` to hold a line, and return it.
fn read_when_written(path: &Path) -> String {
    let start = Instant::now();
    loop {
        if let Ok(text) = fs::read_to_string(path)
            && text.ends_with('\n')
        {
            return text.trim().to_string();
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "{} was never written",
            path.display()
        );
        thread::sleep(Duration::from_millis(20));
    }
}

/// A wrap-mode holder whose command writes the CPUs it may use to `out`, then
/// sleeps holding its tokens. Killed (with its group) on drop.
struct Wrapped(Child);

impl Wrapped {
    fn spawn(lock: &Path, flags: &[&str], tokens: usize, pool: usize, out: &Path) -> Self {
        use std::os::unix::process::CommandExt as _;
        let script = format!(
            "grep Cpus_allowed_list /proc/self/status | cut -f2 > '{}.tmp' && mv '{0}.tmp' '{0}'; sleep 30",
            out.display()
        );
        let child = ProcCommand::new(bin())
            .args(flags)
            .args(["--tokens", &tokens.to_string(), "--pool", &pool.to_string()])
            .arg(lock)
            .args(["sh", "-c", &script])
            .stdout(Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap();
        Wrapped(child)
    }
}

impl Drop for Wrapped {
    fn drop(&mut self) {
        // SAFETY: killpg on the group this test started; the child is reaped just below.
        unsafe { libc::killpg(self.0.id() as i32, libc::SIGKILL) };
        let _ = self.0.wait();
    }
}

fn enough_cpus() -> bool {
    let n = online().len();
    if n < 4 {
        eprintln!("skipped: needs 4 online CPUs, this machine has {n}");
    }
    n >= 4
}

#[test]
fn a_reader_runs_on_its_slots_cpus_disjoint_from_the_next() {
    if !enough_cpus() {
        return;
    }
    let dir = TempDir::new().unwrap();
    let lock = dir.child("lock");
    let online = online();
    let pool = online.len();

    let first = dir.child("first");
    let _a = Wrapped::spawn(lock.path(), &["--cpus"], 2, pool, first.path());
    check!(read_when_written(first.path()) == cpulist(&online[0..2]));

    let second = dir.child("second");
    let _b = Wrapped::spawn(lock.path(), &["--cpus"], 2, pool, second.path());
    check!(
        read_when_written(second.path()) == cpulist(&online[2..4]),
        "the second reader takes the next free slots, so the next CPUs"
    );
}

#[test]
fn a_writer_is_not_confined() {
    if !enough_cpus() {
        return;
    }
    let dir = TempDir::new().unwrap();
    let out = dir.child("out");
    let pool = online().len();
    let _w = Wrapped::spawn(
        dir.child("lock").path(),
        &["--cpus"],
        pool,
        pool,
        out.path(),
    );
    check!(read_when_written(out.path()) == own_cpus());
}

#[test]
fn without_the_flag_nothing_is_confined() {
    if !enough_cpus() {
        return;
    }
    let dir = TempDir::new().unwrap();
    let out = dir.child("out");
    let pool = online().len();
    let _r = Wrapped::spawn(dir.child("lock").path(), &[], 2, pool, out.path());
    check!(read_when_written(out.path()) == own_cpus());
}

#[test]
fn descriptor_mode_prints_the_cpus_for_the_caller() {
    if !enough_cpus() {
        return;
    }
    let dir = TempDir::new().unwrap();
    let lock = dir.child("lock");
    let online = online();
    // A pool of 4 here keeps the slot fds within the shell's single-digit range.
    let run = |flags: &str| {
        let script = format!(
            r#"exec 9<>"{lock}"
mkdir -p "{lock}.slots"
exec 3<>"{lock}.slots/00" 4<>"{lock}.slots/01" 5<>"{lock}.slots/02" 6<>"{lock}.slots/03"
"{bin}" --tokens 3 --pool 4 {flags} --lock-fd 9 --slot-fds 3-6 "{lock}""#,
            lock = lock.path().display(),
            bin = bin(),
        );
        let out = ProcCommand::new("sh")
            .args(["-c", &script])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let with = run("--cpus");
    let lines: Vec<&str> = with.lines().collect();
    check!(lines.len() == 2, "held fds, then CPUs; got {with:?}");
    check!(lines[1] == cpulist(&online[0..3]));
    check!(run("").lines().count() == 1, "no CPU line without --cpus");
}

/// The online CPUs sharing `cpu`'s physical core, `cpu` included.
fn siblings_of(cpu: usize) -> Vec<usize> {
    let path = format!("/sys/devices/system/cpu/cpu{cpu}/topology/thread_siblings_list");
    let online = online();
    let mut cpus = parse_cpulist(&fs::read_to_string(path).unwrap());
    cpus.retain(|c| online.contains(c));
    cpus
}

fn parse_cpulist(text: &str) -> Vec<usize> {
    let mut cpus = Vec::new();
    for part in text.trim().split(',') {
        match part.split_once('-') {
            Some((a, b)) => cpus.extend(a.parse::<usize>().unwrap()..=b.parse().unwrap()),
            None => cpus.push(part.parse().unwrap()),
        }
    }
    cpus
}

/// Whether the first online CPU shares its core with another: an SMT machine.
fn smt() -> bool {
    let shared = enough_cpus() && siblings_of(online()[0]).len() > 1;
    if !shared {
        eprintln!("skipped: needs a machine whose cores run two threads");
    }
    shared
}

#[test]
fn a_cores_reader_never_shares_a_core_with_another_holder() {
    if !smt() {
        return;
    }
    let dir = TempDir::new().unwrap();
    let lock = dir.child("lock");
    let online = online();
    let pool = online.len();

    let single = dir.child("single");
    let _a = Wrapped::spawn(lock.path(), &["--cpus"], 1, pool, single.path());
    check!(read_when_written(single.path()) == cpulist(&online[0..1]));

    let taken = siblings_of(online[0]);
    let free_core = online
        .iter()
        .map(|&cpu| siblings_of(cpu))
        .find(|core| !core.iter().any(|c| taken.contains(c)))
        .unwrap();
    let whole = dir.child("whole");
    let _b = Wrapped::spawn(
        lock.path(),
        &["--cpus", "--cores"],
        free_core.len(),
        pool,
        whole.path(),
    );
    check!(
        read_when_written(whole.path()) == cpulist(&free_core),
        "the cores reader skips CPU {}'s core, half held, for the first whole free one",
        online[0]
    );
}

#[test]
fn a_cores_reader_rounds_its_tokens_up_to_whole_cores() {
    if !smt() {
        return;
    }
    let dir = TempDir::new().unwrap();
    let out = dir.child("out");
    let pool = online().len();
    let _r = Wrapped::spawn(
        dir.child("lock").path(),
        &["--cpus", "--cores"],
        3,
        pool,
        out.path(),
    );
    let got = parse_cpulist(&read_when_written(out.path()));
    check!(
        got.len() > 3,
        "3 tokens round up to whole cores; got {got:?}"
    );
    for &cpu in &got {
        let core = siblings_of(cpu);
        check!(
            core.iter().all(|c| got.contains(c)),
            "CPU {cpu}'s core {core:?} is held whole; got {got:?}"
        );
    }
}

#[test]
fn cores_needs_cpus() {
    let dir = TempDir::new().unwrap();
    let out = ProcCommand::new(bin())
        .args(["--cores", "--tokens", "1", "--pool", "2"])
        .arg(dir.child("lock").path())
        .arg("true")
        .output()
        .unwrap();
    check!(!out.status.success());
    check!(String::from_utf8_lossy(&out.stderr).contains("--cpus"));
}
