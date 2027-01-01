//! What a group of processes spends, read from `/proc`.
//!
//! A token holder's work is not always below it in the process tree: a test
//! runner's setup step can leave a detached process holding the tokens while
//! the runner itself is a stranger to it. With `--cpus` that work is still
//! recognisable, because it runs confined to the CPUs of the slots held and no
//! other holder's does. So a [`Group`] is a process tree plus every process
//! confined to a set of CPUs.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::time::Duration;

use crate::cpus;

/// `kthreadd`, the parent of every kernel thread. Per-CPU kernel threads are
/// confined to one CPU without being anybody's work.
const KTHREADD: i32 = 2;

/// What `/proc/<pid>/stat` says about one process.
#[derive(Clone, Copy)]
pub struct Proc {
    pub ppid: i32,
    /// utime + stime, in clock ticks: the CPU it used itself.
    pub own_ticks: u64,
    /// cutime + cstime: the CPU of the children it has reaped, over their whole
    /// lives, and of the children those had reaped.
    pub reaped_ticks: u64,
    /// When it started, in clock ticks since boot. With the pid, its identity.
    pub start_ticks: u64,
}

pub type Procs = HashMap<i32, Proc>;

fn read_proc(pid: i32) -> Option<Proc> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // Fields after the command name, which is parenthesised and may hold
    // spaces or parentheses itself: field 3 (state) is index 0.
    let rest = &stat[stat.rfind(')')? + 1..];
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let num = |field: usize| -> Option<u64> { fields.get(field - 3)?.parse().ok() };
    Some(Proc {
        ppid: fields.get(1)?.parse().ok()?,
        own_ticks: num(14)? + num(15)?,
        reaped_ticks: num(16)? + num(17)?,
        start_ticks: num(22)?,
    })
}

pub fn pids() -> Vec<i32> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
        .collect()
}

/// Every process on the machine.
pub fn read_procs() -> Procs {
    read_these(pids())
}

/// Those of `pids` that are still there.
pub fn read_these(pids: impl IntoIterator<Item = i32>) -> Procs {
    pids.into_iter()
        .filter_map(|pid| Some((pid, read_proc(pid)?)))
        .collect()
}

/// Whether this process sees every process of the machine, and so every lock in
/// `/proc/locks`. In a container's pid namespace the kernel leaves out a lock
/// whose taker it cannot name there, such as one that has exited.
pub fn in_first_pid_namespace() -> bool {
    /// `PROC_PID_INIT_INO`, fixed in the kernel's source.
    const FIRST: u64 = 0xEFFF_FFFC;
    fs::metadata("/proc/self/ns/pid").is_ok_and(|ns| ns.ino() == FIRST)
}

pub fn clock_ticks_per_sec() -> f64 {
    // SAFETY: sysconf takes no pointers and only reads a constant.
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if ticks > 0 { ticks as f64 } else { 100.0 }
}

/// The processes doing one holder's work.
pub struct Group {
    root: i32,
    confined_to: Option<cpus::Mask>,
}

impl Group {
    /// `root`'s process tree, and every process confined to `held`, the CPUs of
    /// the slots it holds. `held` picks nobody out, and is ignored, when it is
    /// empty or covers every one of the `online` CPUs.
    pub fn new(root: i32, held: &[usize], online: &[usize]) -> Self {
        let distinguishing = !held.is_empty() && online.iter().any(|cpu| !held.contains(cpu));
        Group {
            root,
            confined_to: distinguishing.then(|| cpus::Mask::of(held)),
        }
    }

    /// Its members among `procs`. Affinities are read now, so call it as soon
    /// as `procs` has been.
    pub fn members(&self, procs: &Procs) -> BTreeSet<i32> {
        let mut members = tree(self.root, procs);
        if let Some(held) = &self.confined_to {
            members.extend(procs.iter().filter_map(|(&pid, proc)| {
                let kernel = pid == KTHREADD || proc.ppid == KTHREADD;
                (!kernel && cpus::Mask::allowed(pid)?.within(held)).then_some(pid)
            }));
        }
        members
    }
}

/// Every descendant of `root`, `root` included.
fn tree(root: i32, procs: &Procs) -> BTreeSet<i32> {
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

/// How long each thread has been runnable without a CPU to run on, since it
/// started, by thread id.
pub type Delays = HashMap<i32, Duration>;

/// The run delays of every thread of `pids`. Empty on a kernel that does not
/// account for them.
pub fn read_delays(pids: &BTreeSet<i32>) -> Delays {
    let mut delays = Delays::new();
    for pid in pids {
        let Ok(threads) = fs::read_dir(format!("/proc/{pid}/task")) else {
            continue; // it has exited
        };
        delays.extend(threads.flatten().filter_map(|thread| {
            let tid = thread.file_name().to_str()?.parse().ok()?;
            let schedstat = fs::read_to_string(thread.path().join("schedstat")).ok()?;
            Some((tid, parse_delay(&schedstat)?))
        }));
    }
    delays
}

/// `schedstat` is time run, time waited to run (both ns), and turns run.
fn parse_delay(schedstat: &str) -> Option<Duration> {
    let ns = schedstat.split_whitespace().nth(1)?.parse().ok()?;
    Some(Duration::from_nanos(ns))
}

/// How long the threads living at the end of `elapsed` waited for a CPU during
/// it, summed. A thread that ended in between is missed, so this can be short
/// of the truth. No thread counts more than `elapsed`, whatever a reused id or
/// a newcomer's past would say.
pub fn waited_between(before: &Delays, after: &Delays, elapsed: Duration) -> Duration {
    after
        .iter()
        .map(|(tid, now)| {
            let was = before.get(tid).copied().unwrap_or_default();
            now.saturating_sub(was).min(elapsed)
        })
        .sum()
}

/// CPU ticks a group used between two snapshots, given its members at each.
///
/// A member counts its growth since `before`, or everything if it started
/// since. One that exited in between is in its parent's reaped time, with its
/// *whole life's* CPU, so what it had already used by `before` comes off that
/// again.
pub fn ticks_between(
    before: &Procs,
    were: &BTreeSet<i32>,
    after: &Procs,
    are: &BTreeSet<i32>,
) -> u64 {
    // The same process in the other snapshot, not one that reused its pid.
    let same = |procs: &Procs, pid: i32, proc: &Proc| {
        procs
            .get(&pid)
            .copied()
            .filter(|p| p.start_ticks == proc.start_ticks)
    };
    let (mut own, mut reaped) = (0, 0);
    for &pid in are {
        let Some(now) = after.get(&pid) else { continue };
        let (own_was, reaped_was) =
            same(before, pid, now).map_or((0, 0), |was| (was.own_ticks, was.reaped_ticks));
        own += now.own_ticks.saturating_sub(own_was);
        reaped += now.reaped_ticks.saturating_sub(reaped_was);
    }
    let exited: u64 = were
        .iter()
        .filter_map(|&pid| Some((pid, before.get(&pid)?)))
        .filter(|&(pid, was)| same(after, pid, was).is_none())
        .map(|(_, was)| was.own_ticks + was.reaped_ticks)
        .sum();
    // Saturating apart from `own`: an exit nobody in the group reaped must not
    // eat into what the living members used.
    own + reaped.saturating_sub(exited)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// (pid, ppid, own, reaped, start)
    fn procs(rows: &[(i32, i32, u64, u64, u64)]) -> Procs {
        rows.iter()
            .map(|&(pid, ppid, own_ticks, reaped_ticks, start_ticks)| {
                let proc = Proc {
                    ppid,
                    own_ticks,
                    reaped_ticks,
                    start_ticks,
                };
                (pid, proc)
            })
            .collect()
    }

    fn spent(before: &Procs, after: &Procs) -> u64 {
        ticks_between(before, &tree(10, before), after, &tree(10, after))
    }

    #[test]
    fn a_living_tree_counts_its_growth_and_a_new_child_in_full() {
        let before = procs(&[(10, 1, 5, 0, 0), (11, 10, 100, 0, 1), (99, 1, 0, 0, 0)]);
        let after = procs(&[
            (10, 1, 6, 0, 0),
            (11, 10, 130, 0, 1),
            (12, 11, 7, 0, 9),
            (99, 1, 500, 0, 0),
        ]);
        assert_eq!(spent(&before, &after), 1 + 30 + 7);
    }

    #[test]
    fn a_child_reaped_in_between_counts_only_what_it_used_in_between() {
        // 11 had used 700 of the 750 ticks its parent reaps.
        let before = procs(&[(10, 1, 5, 0, 0), (11, 10, 700, 0, 1)]);
        let after = procs(&[(10, 1, 5, 750, 0)]);
        assert_eq!(spent(&before, &after), 50);
    }

    #[test]
    fn an_exit_nobody_reaped_does_not_hide_the_living() {
        let before = procs(&[(10, 1, 5, 0, 0), (11, 10, 700, 0, 1)]);
        let after = procs(&[(10, 1, 45, 0, 0)]);
        assert_eq!(spent(&before, &after), 40);
    }

    #[test]
    fn a_reused_pid_is_a_new_process() {
        let before = procs(&[(10, 1, 5, 0, 0), (11, 10, 700, 0, 1)]);
        let after = procs(&[(10, 1, 5, 700, 0), (11, 10, 9, 0, 8)]);
        assert_eq!(spent(&before, &after), 9);
    }

    #[test]
    fn waiting_is_each_living_threads_growth_and_never_more_than_the_interval() {
        let ms = Duration::from_millis;
        let before = Delays::from([(1, ms(500)), (2, ms(9000)), (3, ms(40))]);
        // 1 waited 200, 2's id was reused, 3 ended, 4 is new, 5 has a past.
        let after = Delays::from([(1, ms(700)), (2, ms(5)), (4, ms(30)), (5, ms(60_000))]);
        let waited = waited_between(&before, &after, ms(1000));
        assert_eq!(waited, ms(200 + 30 + 1000));
    }

    #[test]
    fn a_threads_delay_is_the_second_number_of_its_schedstat() {
        assert_eq!(
            parse_delay("4094 2500 3\n"),
            Some(Duration::from_nanos(2500))
        );
        assert_eq!(parse_delay(""), None);
    }

    #[test]
    fn a_process_that_joins_the_group_counts_from_the_snapshot_before() {
        let before = procs(&[(10, 1, 0, 0, 0), (20, 1, 9000, 0, 1)]);
        let after = procs(&[(10, 1, 0, 0, 0), (20, 1, 9010, 0, 1)]);
        let (were, are) = (BTreeSet::from([10]), BTreeSet::from([10, 20]));
        assert_eq!(ticks_between(&before, &were, &after, &are), 10);
    }
}
