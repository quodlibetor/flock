//! `flock --status <lockfile>`: who holds a token pool, who waits on it, and
//! whether a holder has stalled while holding tokens.
//!
//! Read-only: it opens none of the pool's files and takes no lock, so it
//! answers even while the pool is wedged. Everything comes from `/proc`, so it
//! is Linux-only.
//!
//! ## Who owns a lock
//!
//! `/proc/locks` names the pid that *took* each lock, which in descriptor mode
//! is a `flock` process that has already exited: the lock lives on the
//! caller's inherited descriptor. So holders come from `/proc/<pid>/fdinfo`,
//! whose `lock:` lines list the locks held on that descriptor's open file
//! description, in every process that has it open. The pids that hold any of
//! the pool's locks are grouped into *parties*: a pid belongs to the party of
//! its highest ancestor that also holds one (a descriptor-mode caller and the
//! `flock` it is running share descriptors; the caller is the party).
//!
//! `/proc/locks` still supplies the waiters: its `->` lines are the processes
//! blocked on a lock, and those are live `flock` processes.
//!
//! ## Idle holders
//!
//! A holder's process tree is sampled twice, `--sample` apart. A holder up for
//! at least `--idle-after` whose whole tree used less than [`IDLE_CPU_SHARE`] of
//! one CPU over the sample is flagged idle, and `--status` exits
//! [`EXIT_IDLE_HOLDER`]. The process's age stands in for how long it has held
//! its tokens, which `/proc` does not record: a process that has just acquired
//! after a long wait is busy starting its work, so the CPU half of the test is
//! what keeps it unflagged.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Serialize;

use crate::holder;

/// Exit code of `--status` when at least one holder is flagged idle.
pub const EXIT_IDLE_HOLDER: i32 = 3;

/// A holder whose process tree used less than this share of one CPU over the
/// sample is idle.
const IDLE_CPU_SHARE: f64 = 0.02;

/// Longest command line shown, in characters.
const CMDLINE_MAX: usize = 200;

pub struct Options {
    pub idle_after: Duration,
    pub sample: Duration,
    pub json: bool,
}

/// Which of the pool's files a lock is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum PoolFile {
    Main,
    Intent,
    Alloc,
    Slot(usize),
}

impl PoolFile {
    fn label(self) -> String {
        match self {
            PoolFile::Main => "lockfile".to_owned(),
            PoolFile::Intent => ".intent".to_owned(),
            PoolFile::Alloc => ".alloc".to_owned(),
            PoolFile::Slot(i) => format!("slot {i:02}"),
        }
    }
}

/// A file as `/proc/locks` names it: device major, minor, and inode.
type FileKey = (u32, u32, u64);

/// One parsed `/proc/locks` (or fdinfo `lock:`) line.
#[derive(Debug, PartialEq, Eq)]
struct LockLine {
    /// A `->` line: this pid is waiting for the lock, not holding it.
    blocked: bool,
    /// `flock(2)` rather than a POSIX/OFD record lock.
    flock: bool,
    write: bool,
    /// The pid that took (or is waiting for) the lock.
    pid: i32,
    file: FileKey,
}

/// Parse a lock line: `N: [-> ]FLOCK  ADVISORY  WRITE <pid> <maj>:<min>:<ino> <start> <end>`,
/// with any `lock:` prefix fdinfo puts on it. The device numbers are hex.
fn parse_lock_line(line: &str) -> Option<LockLine> {
    let line = line.strip_prefix("lock:").unwrap_or(line);
    let mut words = line.split_whitespace();
    words.next()?; // "N:"
    let mut kind = words.next()?;
    let blocked = kind == "->";
    if blocked {
        kind = words.next()?;
    }
    words.next()?; // ADVISORY / MANDATORY
    let write = match words.next()? {
        "WRITE" => true,
        "READ" => false,
        _ => return None,
    };
    let pid = words.next()?.parse().ok()?;
    let mut dev = words.next()?.split(':');
    let major = u32::from_str_radix(dev.next()?, 16).ok()?;
    let minor = u32::from_str_radix(dev.next()?, 16).ok()?;
    let ino = dev.next()?.parse().ok()?;
    Some(LockLine {
        blocked,
        flock: kind == "FLOCK",
        write,
        pid,
        file: (major, minor, ino),
    })
}

fn file_key(path: &Path) -> Result<FileKey> {
    let meta = fs::metadata(path).with_context(|| format!("reading {}", path.display()))?;
    let dev = meta.dev();
    Ok((libc::major(dev), libc::minor(dev), meta.ino()))
}

/// The pool's files that exist, by key, and the pool's size (its slot files).
fn pool_files(lockfile: &Path) -> Result<(HashMap<FileKey, PoolFile>, usize)> {
    let mut files = HashMap::new();
    files.insert(file_key(lockfile)?, PoolFile::Main);
    let name = lockfile.file_name().unwrap_or_default().to_string_lossy();
    let sibling = |suffix: &str| lockfile.with_file_name(format!("{name}{suffix}"));
    for (suffix, which) in [(".intent", PoolFile::Intent), (".alloc", PoolFile::Alloc)] {
        if let Ok(key) = file_key(&sibling(suffix)) {
            files.insert(key, which);
        }
    }
    let mut pool = 0;
    if let Ok(entries) = fs::read_dir(sibling(".slots")) {
        for entry in entries.flatten() {
            let Some(index) = entry.file_name().to_str().and_then(|n| n.parse().ok()) else {
                continue;
            };
            if let Ok(key) = file_key(&entry.path()) {
                files.insert(key, PoolFile::Slot(index));
                pool += 1;
            }
        }
    }
    Ok((files, pool))
}

/// What `/proc/<pid>/stat` says about one process.
#[derive(Clone, Copy)]
struct Proc {
    ppid: i32,
    /// utime + stime + cutime + cstime, in clock ticks: its own CPU and that of
    /// the children it has reaped, so a child that exits mid-sample still counts.
    cpu_ticks: u64,
    /// When it started, in clock ticks since boot.
    start_ticks: u64,
}

fn read_proc(pid: i32) -> Option<Proc> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // Fields after the command name, which is parenthesised and may hold
    // spaces or parentheses itself: field 3 (state) is index 0.
    let rest = &stat[stat.rfind(')')? + 1..];
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let num = |field: usize| -> Option<u64> { fields.get(field - 3)?.parse().ok() };
    Some(Proc {
        ppid: fields.get(1)?.parse().ok()?,
        cpu_ticks: num(14)? + num(15)? + num(16)? + num(17)?,
        start_ticks: num(22)?,
    })
}

fn pids() -> Vec<i32> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
        .collect()
}

fn read_procs() -> HashMap<i32, Proc> {
    pids()
        .into_iter()
        .filter_map(|pid| Some((pid, read_proc(pid)?)))
        .collect()
}

fn cmdline(pid: i32) -> Vec<String> {
    fs::read(format!("/proc/{pid}/cmdline"))
        .map(|bytes| {
            bytes
                .split(|&b| b == 0)
                .filter(|arg| !arg.is_empty())
                .map(|arg| String::from_utf8_lossy(arg).into_owned())
                .collect()
        })
        .unwrap_or_default()
}

fn shown_cmdline(pid: i32) -> String {
    let joined = cmdline(pid).join(" ");
    if joined.chars().count() <= CMDLINE_MAX {
        return joined;
    }
    let mut cut: String = joined.chars().take(CMDLINE_MAX).collect();
    cut.push('…');
    cut
}

fn cwd(pid: i32) -> Option<String> {
    fs::read_link(format!("/proc/{pid}/cwd"))
        .ok()
        .map(|p| p.display().to_string())
}

/// The `--tokens` a `flock` command line asks for.
fn tokens_arg(args: &[String]) -> Option<usize> {
    args.iter().enumerate().find_map(|(i, arg)| {
        if arg == "--tokens" {
            args.get(i + 1)?.parse().ok()
        } else {
            arg.strip_prefix("--tokens=")?.parse().ok()
        }
    })
}

/// Every pool lock held, as (holding pid, file, write), from each process's fdinfo.
fn held_locks(files: &HashMap<FileKey, PoolFile>) -> Vec<(i32, PoolFile, bool)> {
    let mut held = Vec::new();
    for pid in pids() {
        let Ok(fds) = fs::read_dir(format!("/proc/{pid}/fdinfo")) else {
            continue; // gone, or another user's
        };
        for fd in fds.flatten() {
            let Ok(info) = fs::read_to_string(fd.path()) else {
                continue;
            };
            for line in info.lines().filter(|l| l.starts_with("lock:")) {
                if let Some(lock) = parse_lock_line(line).filter(|l| l.flock && !l.blocked)
                    && let Some(&which) = files.get(&lock.file)
                {
                    held.push((pid, which, lock.write));
                }
            }
        }
    }
    held
}

/// One party's share of the pool: what the processes rooted at it hold.
#[derive(Default)]
struct Party {
    slots: BTreeSet<usize>,
    /// The lockfile's lock: `Some(true)` exclusive, `Some(false)` shared.
    main: Option<bool>,
    /// The member holding `.alloc`, if any: the party is allocating, not running.
    alloc: Option<i32>,
}

/// The highest ancestor of `pid` (itself included) whose parent is not in `members`.
fn root_of(pid: i32, members: &BTreeSet<i32>, procs: &HashMap<i32, Proc>) -> i32 {
    let mut root = pid;
    while let Some(parent) = procs.get(&root).map(|p| p.ppid)
        && members.contains(&parent)
        && parent != root
    {
        root = parent;
    }
    root
}

fn parties(held: &[(i32, PoolFile, bool)], procs: &HashMap<i32, Proc>) -> BTreeMap<i32, Party> {
    let members: BTreeSet<i32> = held.iter().map(|&(pid, _, _)| pid).collect();
    let mut parties: BTreeMap<i32, Party> = BTreeMap::new();
    for &(pid, which, write) in held {
        let party = parties.entry(root_of(pid, &members, procs)).or_default();
        match which {
            PoolFile::Main => party.main = Some(party.main.unwrap_or(false) || write),
            PoolFile::Slot(i) => {
                party.slots.insert(i);
            }
            PoolFile::Alloc => party.alloc = Some(pid),
            PoolFile::Intent => {}
        }
    }
    parties
}

/// Every descendant of `root`, `root` included.
fn tree(root: i32, procs: &HashMap<i32, Proc>) -> BTreeSet<i32> {
    let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
    for (&pid, proc) in procs {
        children.entry(proc.ppid).or_default().push(pid);
    }
    let mut tree = BTreeSet::from([root]);
    let mut stack = vec![root];
    while let Some(pid) = stack.pop() {
        for &child in children.get(&pid).into_iter().flatten() {
            if tree.insert(child) {
                stack.push(child);
            }
        }
    }
    tree
}

/// CPU ticks `root`'s tree used between two snapshots. A process present in
/// both counts its growth; one that started in between counts in full; one
/// that exited was reaped into an ancestor's cutime/cstime.
fn tree_ticks(root: i32, before: &HashMap<i32, Proc>, after: &HashMap<i32, Proc>) -> u64 {
    tree(root, after)
        .into_iter()
        .map(|pid| {
            let now = after.get(&pid).map_or(0, |p| p.cpu_ticks);
            match before.get(&pid) {
                // The same pid, unless it was reused by a process started since.
                Some(was) if was.start_ticks == after[&pid].start_ticks => {
                    now.saturating_sub(was.cpu_ticks)
                }
                _ => now,
            }
        })
        .sum()
}

fn clock_ticks_per_sec() -> f64 {
    // SAFETY: sysconf takes no pointers and only reads a constant.
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if ticks > 0 { ticks as f64 } else { 100.0 }
}

fn uptime_secs() -> Result<f64> {
    let text = fs::read_to_string("/proc/uptime").context("reading /proc/uptime")?;
    text.split_whitespace()
        .next()
        .and_then(|s| s.parse().ok())
        .context("parsing /proc/uptime")
}

#[derive(Serialize)]
struct Report {
    lockfile: String,
    pool: usize,
    held: usize,
    free: usize,
    sample_secs: f64,
    idle_after_secs: f64,
    holders: Vec<Holder>,
    allocating: Option<Allocating>,
    waiters: Vec<Waiter>,
    /// `<lockfile>.holder`: the last holder that wrote one. A hint, often stale.
    sidecar: Option<String>,
}

#[derive(Serialize)]
struct Holder {
    pid: i32,
    tokens: usize,
    /// Holds the lockfile exclusive: a full-pool writer, or a plain `flock` holder.
    whole_pool: bool,
    age_secs: f64,
    /// The share of one CPU its process tree used over the sample; None with no sample.
    cpu_share: Option<f64>,
    idle: bool,
    cwd: Option<String>,
    cmdline: String,
}

#[derive(Serialize)]
struct Allocating {
    pid: i32,
    /// The process holding `.alloc` (a `flock`), in `pid`'s tree.
    flock_pid: i32,
    has: usize,
    wants: Option<usize>,
    cwd: Option<String>,
    cmdline: String,
}

#[derive(Serialize)]
struct Waiter {
    pid: i32,
    on: String,
    exclusive: bool,
    wants: Option<usize>,
    cmdline: String,
    parent_pid: Option<i32>,
    parent_cmdline: Option<String>,
}

/// Print the pool's status; the exit code is [`EXIT_IDLE_HOLDER`] when a holder is idle.
pub fn run(lockfile: &Path, opts: &Options) -> Result<i32> {
    if !lockfile.exists() {
        bail!("no lockfile at {}", lockfile.display());
    }
    let (files, pool) = pool_files(lockfile)?;
    let held = held_locks(&files);
    // After the scan, so every pid it found has a parent to group it by.
    let before = read_procs();
    let parties = parties(&held, &before);

    let locks = fs::read_to_string("/proc/locks").context("reading /proc/locks")?;
    let mut waiters: BTreeMap<i32, (PoolFile, bool)> = BTreeMap::new();
    for lock in locks.lines().filter_map(parse_lock_line) {
        if lock.blocked
            && lock.flock
            && let Some(&which) = files.get(&lock.file)
        {
            waiters.insert(lock.pid, (which, lock.write));
        }
    }

    let running: Vec<(i32, &Party)> = parties
        .iter()
        // A shared hold on the lockfile with no slots is a reader on its way
        // to the allocator: it waits, it does not hold.
        .filter(|(_, p)| p.alloc.is_none() && (!p.slots.is_empty() || p.main == Some(true)))
        .map(|(&pid, p)| (pid, p))
        .collect();
    let sampled = !running.is_empty() && !opts.sample.is_zero();
    let after = if sampled {
        thread::sleep(opts.sample);
        read_procs()
    } else {
        before.clone()
    };
    let ticks_per_sec = clock_ticks_per_sec();
    let uptime = uptime_secs()?;

    let mut holders: Vec<Holder> = running
        .iter()
        .map(|&(pid, party)| {
            let age_secs = before
                .get(&pid)
                .map_or(0.0, |p| uptime - p.start_ticks as f64 / ticks_per_sec);
            let cpu_share = sampled.then(|| {
                tree_ticks(pid, &before, &after) as f64 / ticks_per_sec / opts.sample.as_secs_f64()
            });
            let idle = cpu_share.is_some_and(|share| share < IDLE_CPU_SHARE)
                && age_secs >= opts.idle_after.as_secs_f64();
            Holder {
                pid,
                tokens: party.slots.len(),
                whole_pool: party.main == Some(true),
                age_secs,
                cpu_share,
                idle,
                cwd: cwd(pid),
                cmdline: shown_cmdline(pid),
            }
        })
        .collect();
    holders.sort_by_key(|h| std::cmp::Reverse((h.whole_pool, h.tokens)));

    let allocating = parties.iter().find_map(|(&pid, party)| {
        let flock_pid = party.alloc?;
        Some(Allocating {
            pid,
            flock_pid,
            has: party.slots.len(),
            wants: tokens_arg(&cmdline(flock_pid)),
            cwd: cwd(pid),
            cmdline: shown_cmdline(pid),
        })
    });

    let waiters = waiters
        .into_iter()
        .map(|(pid, (which, exclusive))| {
            let parent = before.get(&pid).map(|p| p.ppid);
            Waiter {
                pid,
                on: which.label(),
                exclusive,
                wants: tokens_arg(&cmdline(pid)),
                cmdline: shown_cmdline(pid),
                parent_pid: parent,
                parent_cmdline: parent.map(shown_cmdline),
            }
        })
        .collect();

    let held_tokens = if holders.iter().any(|h| h.whole_pool) {
        pool
    } else {
        holders.iter().map(|h| h.tokens).sum::<usize>() + allocating.as_ref().map_or(0, |a| a.has)
    };
    let report = Report {
        lockfile: lockfile.display().to_string(),
        pool,
        held: held_tokens,
        free: pool.saturating_sub(held_tokens),
        sample_secs: if sampled {
            opts.sample.as_secs_f64()
        } else {
            0.0
        },
        idle_after_secs: opts.idle_after.as_secs_f64(),
        holders,
        allocating,
        waiters,
        sidecar: holder::read(lockfile),
    };
    if opts.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", render(&report));
    }
    Ok(if report.holders.iter().any(|h| h.idle) {
        EXIT_IDLE_HOLDER
    } else {
        0
    })
}

fn duration(secs: f64) -> String {
    let secs = secs.max(0.0) as u64;
    match secs {
        s if s >= 3600 => format!("{}h{:02}m", s / 3600, s % 3600 / 60),
        s if s >= 60 => format!("{}m{:02}s", s / 60, s % 60),
        s => format!("{s}s"),
    }
}

fn place(out: &mut String, cwd: &Option<String>, cmdline: &str) {
    if let Some(cwd) = cwd {
        let _ = writeln!(out, "      cwd {cwd}");
    }
    let _ = writeln!(out, "      cmd {cmdline}");
}

fn render(r: &Report) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "pool {}: {} slots, {} held, {} free",
        r.lockfile, r.pool, r.held, r.free
    );

    let _ = writeln!(out, "\nholding:");
    if r.holders.is_empty() {
        let _ = writeln!(out, "  nobody");
    }
    for h in &r.holders {
        let tokens = if h.whole_pool {
            "the whole pool".to_owned()
        } else {
            format!("{} tokens", h.tokens)
        };
        let cpu = match h.cpu_share {
            Some(share) => format!("cpu {:.1}% over {:.1}s", share * 100.0, r.sample_secs),
            None => "cpu not sampled".to_owned(),
        };
        let idle = if h.idle {
            format!(
                "  IDLE: up over {} and its process tree is using no CPU",
                duration(r.idle_after_secs)
            )
        } else {
            String::new()
        };
        let _ = writeln!(
            out,
            "  pid {}  {tokens}  up {}  {cpu}{idle}",
            h.pid,
            duration(h.age_secs)
        );
        place(&mut out, &h.cwd, &h.cmdline);
    }

    if let Some(a) = &r.allocating {
        let wants = a.wants.map_or("?".to_owned(), |w| w.to_string());
        let _ = writeln!(
            out,
            "\nallocating (one waiter at a time: everyone waiting on .alloc is behind it):"
        );
        let _ = writeln!(
            out,
            "  pid {}  has {} of {wants} tokens  (flock pid {})",
            a.pid, a.has, a.flock_pid
        );
        place(&mut out, &a.cwd, &a.cmdline);
    }

    if !r.waiters.is_empty() {
        let _ = writeln!(out, "\nwaiting:");
    }
    for w in &r.waiters {
        let wants = w.wants.map_or(String::new(), |n| format!("  wants {n}"));
        let _ = writeln!(out, "  pid {}  on {}{wants}", w.pid, w.on);
        if let (Some(ppid), Some(pcmd)) = (w.parent_pid, &w.parent_cmdline) {
            let _ = writeln!(out, "      under pid {ppid}: {pcmd}");
        }
    }

    if let Some(sidecar) = &r.sidecar {
        let _ = writeln!(out, "\nsidecar (a hint; may be stale): {sidecar}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_held_lock_with_hex_device_numbers() {
        assert_eq!(
            parse_lock_line("12: FLOCK  ADVISORY  WRITE 1054921 103:01:2684619905 0 EOF"),
            Some(LockLine {
                blocked: false,
                flock: true,
                write: true,
                pid: 1054921,
                file: (0x103, 0x01, 2684619905),
            })
        );
    }

    #[test]
    fn parses_a_waiter_and_an_fdinfo_line() {
        let waiter =
            parse_lock_line("79: -> FLOCK  ADVISORY  READ 2258090 00:2f:58077819 0 EOF").unwrap();
        assert!(waiter.blocked && !waiter.write);
        assert_eq!(waiter.file, (0, 0x2f, 58077819));
        let fdinfo = parse_lock_line("lock:\t1: FLOCK  ADVISORY  READ 7 00:2f:5 0 EOF").unwrap();
        assert_eq!((fdinfo.pid, fdinfo.blocked), (7, false));
    }

    #[test]
    fn posix_locks_are_not_flock() {
        let posix =
            parse_lock_line("1: POSIX  ADVISORY  READ 2567199 103:01:3960269612 128 128").unwrap();
        assert!(!posix.flock);
    }

    #[test]
    fn finds_the_tokens_argument_in_either_spelling() {
        let args = |s: &str| s.split(' ').map(str::to_owned).collect::<Vec<_>>();
        assert_eq!(
            tokens_arg(&args("flock -v --tokens 44 --pool 64 x")),
            Some(44)
        );
        assert_eq!(tokens_arg(&args("flock --tokens=5 --pool 64 x")), Some(5));
        assert_eq!(tokens_arg(&args("flock x true")), None);
    }

    #[test]
    fn a_party_is_its_highest_member() {
        // 10 (a caller) -> 11 (its flock) -> 12; 20 is unrelated.
        let procs: HashMap<i32, Proc> = [(10, 1), (11, 10), (12, 11), (20, 1)]
            .into_iter()
            .map(|(pid, ppid)| {
                (
                    pid,
                    Proc {
                        ppid,
                        cpu_ticks: 0,
                        start_ticks: 0,
                    },
                )
            })
            .collect();
        let held = [
            (11, PoolFile::Alloc, true),
            (10, PoolFile::Slot(3), true),
            (11, PoolFile::Slot(3), true),
            (20, PoolFile::Main, false),
        ];
        let parties = parties(&held, &procs);
        assert_eq!(parties.keys().copied().collect::<Vec<_>>(), vec![10, 20]);
        assert_eq!(parties[&10].alloc, Some(11));
        assert_eq!(parties[&10].slots.len(), 1);
        assert_eq!(parties[&20].main, Some(false));
    }
}
