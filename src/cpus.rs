//! `--cpus`: a token is a CPU.
//!
//! A pool's tokens only *count* a holder's weight; nothing stops a holder from
//! running more threads than it took tokens for. A test runner that sizes itself
//! to the machine (one worker per CPU) then spills onto every other holder's
//! share, and the pool admits several such runs side by side. `--cpus` makes the
//! weight real: slot `i` is the machine's `i`-th online CPU, and a reader is
//! confined to the CPUs of the slots it holds. Holders run on disjoint CPUs, and
//! a runner that sizes itself from the CPUs it may use (Rust's
//! `available_parallelism`, Node's `os.availableParallelism`, `nproc`) sizes
//! itself to its tokens.
//!
//! The mapping uses the *online* CPUs, not this process's affinity, so every
//! caller on the box maps a slot to the same CPU whatever its own affinity. A
//! pool larger than the online count wraps around. A full-pool writer holds no
//! slots and is not confined: it has the whole box.
//!
//! `--cores` makes a token a *physical core's share*: a reader takes its slots
//! in whole cores, every slot whose CPU shares a core with one it holds, so no
//! other holder runs on a sibling thread of its CPUs (an SMT sibling shares the
//! core's execution units and caches, and halves what each thread gets when
//! both are busy). The cores come from each CPU's
//! `topology/thread_siblings_list`; a CPU whose topology cannot be read is a
//! core of its own, as is every CPU of a machine without SMT, which is
//! `--cpus` unchanged.

use anyhow::{Context, Result, bail};

/// The CPUs slot `indices` stand for, sorted and without repeats.
pub fn for_slots(indices: &[usize], online: &[usize]) -> Vec<usize> {
    let mut cpus: Vec<usize> = indices.iter().map(|&i| online[i % online.len()]).collect();
    cpus.sort_unstable();
    cpus.dedup();
    cpus
}

/// The pool's slots grouped into the physical cores their CPUs belong to.
///
/// Each group lists slot indices in ascending order, and groups come in the
/// order of their lowest slot, so a sweep over the groups visits the pool in
/// slot order a core at a time. `siblings(cpu)` is the CPUs sharing `cpu`'s
/// core (the CPU itself included), or `None` when unknown, which makes it a
/// core of its own. Slots that wrap onto the same CPU (a pool larger than the
/// online count) share its core's group. A pool smaller than the online count
/// leaves out the CPUs of its last slots' siblings, so those slots are cores
/// of one slot: holders still never share a core, but an unpooled process may
/// run on the sibling.
pub fn core_groups(
    pool: usize,
    online: &[usize],
    siblings: impl Fn(usize) -> Option<Vec<usize>>,
) -> Vec<Vec<usize>> {
    let mut keys: Vec<Vec<usize>> = Vec::new();
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for slot in 0..pool {
        let cpu = online[slot % online.len()];
        let mut key = siblings(cpu)
            .filter(|s| s.contains(&cpu))
            .unwrap_or_else(|| vec![cpu]);
        key.sort_unstable();
        key.dedup();
        // Overlapping, not equal: a CPU whose own list could not be read still
        // joins the core a sibling's list puts it in.
        match keys.iter().position(|k| k.iter().any(|c| key.contains(c))) {
            Some(g) => {
                keys[g].extend(key);
                keys[g].sort_unstable();
                keys[g].dedup();
                groups[g].push(slot);
            }
            None => {
                keys.push(key);
                groups.push(vec![slot]);
            }
        }
    }
    groups
}

/// The CPUs sharing `cpu`'s physical core, from sysfs; `None` when it cannot be read.
#[cfg(target_os = "linux")]
pub fn siblings(cpu: usize) -> Option<Vec<usize>> {
    let path = format!("/sys/devices/system/cpu/cpu{cpu}/topology/thread_siblings_list");
    parse_list(&std::fs::read_to_string(path).ok()?).ok()
}

#[cfg(not(target_os = "linux"))]
pub fn siblings(_cpu: usize) -> Option<Vec<usize>> {
    None
}

/// Parse a kernel cpulist (`0-3,8,10-11`).
pub fn parse_list(text: &str) -> Result<Vec<usize>> {
    let mut cpus = Vec::new();
    for part in text.trim().split(',').filter(|p| !p.is_empty()) {
        match part.split_once('-') {
            Some((first, last)) => {
                let first: usize = first
                    .parse()
                    .with_context(|| format!("cpulist range {part:?}"))?;
                let last: usize = last
                    .parse()
                    .with_context(|| format!("cpulist range {part:?}"))?;
                if last < first {
                    bail!("cpulist range {part:?} ends below its start");
                }
                cpus.extend(first..=last);
            }
            None => cpus.push(
                part.parse()
                    .with_context(|| format!("cpulist entry {part:?}"))?,
            ),
        }
    }
    if cpus.is_empty() {
        bail!("empty cpulist");
    }
    Ok(cpus)
}

/// Format sorted CPUs as a kernel cpulist (`0-3,8`), the form `taskset -c` takes.
pub fn format_list(cpus: &[usize]) -> String {
    let mut parts = Vec::new();
    let mut i = 0;
    while i < cpus.len() {
        let start = cpus[i];
        let mut end = start;
        while i + 1 < cpus.len() && cpus[i + 1] == end + 1 {
            i += 1;
            end = cpus[i];
        }
        parts.push(if start == end {
            start.to_string()
        } else {
            format!("{start}-{end}")
        });
        i += 1;
    }
    parts.join(",")
}

/// The machine's online CPUs.
#[cfg(target_os = "linux")]
pub fn online() -> Result<Vec<usize>> {
    let path = "/sys/devices/system/cpu/online";
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {path}"))?;
    parse_list(&text).with_context(|| format!("parsing {path}"))
}

#[cfg(not(target_os = "linux"))]
pub fn online() -> Result<Vec<usize>> {
    bail!("--cpus is only supported on Linux");
}

/// Confine the calling thread, and so every process it starts from now on, to `cpus`.
#[cfg(target_os = "linux")]
pub fn confine(cpus: &[usize]) -> Result<()> {
    // SAFETY: `cpu_set_t` is plain data; zeroed is the empty set CPU_ZERO makes.
    let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    let capacity = 8 * std::mem::size_of::<libc::cpu_set_t>();
    for &cpu in cpus {
        if cpu >= capacity {
            bail!("CPU {cpu} is beyond the {capacity} sched_setaffinity(2) can name");
        }
        // SAFETY: `cpu` was checked to be below the set's capacity just above.
        unsafe { libc::CPU_SET(cpu, &mut set) };
    }
    // SAFETY: pid 0 is the calling thread; `set` is a valid cpu_set_t of the size passed.
    let rc = unsafe { libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("confining to CPUs {}", format_list(cpus)));
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn confine(_cpus: &[usize]) -> Result<()> {
    bail!("--cpus is only supported on Linux");
}

/// A set of CPUs as the kernel's affinity bitmask.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mask([libc::c_ulong; Mask::WORDS]);

#[cfg(target_os = "linux")]
impl Mask {
    const WORDS: usize =
        std::mem::size_of::<libc::cpu_set_t>() / std::mem::size_of::<libc::c_ulong>();

    /// `cpus` as a mask, without any CPU beyond what an affinity mask can name.
    pub fn of(cpus: &[usize]) -> Self {
        let bits = libc::c_ulong::BITS as usize;
        let mut words = [0; Self::WORDS];
        for &cpu in cpus {
            if let Some(word) = words.get_mut(cpu / bits) {
                *word |= 1 << (cpu % bits);
            }
        }
        Mask(words)
    }

    /// The CPUs `pid` may run on; `None` when it is gone.
    pub fn allowed(pid: i32) -> Option<Self> {
        let mut words = [0; Self::WORDS];
        // SAFETY: `words` is a writable buffer of exactly the size passed, and
        // cpu_set_t is an array of c_ulong, so it is aligned for one.
        let rc = unsafe {
            libc::sched_getaffinity(
                pid,
                std::mem::size_of::<libc::cpu_set_t>(),
                words.as_mut_ptr().cast::<libc::cpu_set_t>(),
            )
        };
        (rc == 0).then_some(Mask(words))
    }

    /// Whether every CPU of this mask is in `other`.
    pub fn within(&self, other: &Mask) -> bool {
        self.0.iter().zip(&other.0).all(|(a, b)| a & !b == 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cpulist_round_trips() {
        let cpus = parse_list("0-3,8,10-11\n").unwrap();
        assert_eq!(cpus, vec![0, 1, 2, 3, 8, 10, 11]);
        assert_eq!(format_list(&cpus), "0-3,8,10-11");
        assert_eq!(format_list(&[5]), "5");
    }

    #[test]
    fn a_malformed_cpulist_is_an_error() {
        assert!(parse_list("").is_err());
        assert!(parse_list("3-1").is_err());
        assert!(parse_list("a").is_err());
    }

    #[test]
    fn slots_map_to_the_online_cpus_in_order_wrapping_past_the_end() {
        let online = [0, 1, 4, 5];
        assert_eq!(for_slots(&[3, 0], &online), vec![0, 5]);
        assert_eq!(
            for_slots(&[2, 6], &online),
            vec![4],
            "slot 6 wraps onto slot 2's CPU"
        );
    }

    /// A Threadripper's numbering: CPU `i` and `i + 4` share a core.
    fn split_pairs(cpu: usize) -> Option<Vec<usize>> {
        Some(vec![cpu % 4, cpu % 4 + 4])
    }

    #[test]
    fn slots_group_by_the_core_of_their_cpu() {
        let online: Vec<usize> = (0..8).collect();
        assert_eq!(
            core_groups(8, &online, split_pairs),
            vec![vec![0, 4], vec![1, 5], vec![2, 6], vec![3, 7]]
        );
        let adjacent = |cpu: usize| Some(vec![cpu & !1, cpu | 1]);
        assert_eq!(
            core_groups(4, &[0, 1, 2, 3], adjacent),
            vec![vec![0, 1], vec![2, 3]]
        );
    }

    #[test]
    fn an_unknown_or_offline_topology_leaves_each_cpu_a_core_of_its_own() {
        let online = [0, 1, 2];
        assert_eq!(
            core_groups(3, &online, |_| None),
            vec![vec![0], vec![1], vec![2]]
        );
        // A siblings list that does not name the CPU itself is not believed.
        assert_eq!(
            core_groups(2, &[0, 1], |_| Some(vec![7])),
            vec![vec![0], vec![1]]
        );
    }

    #[test]
    fn a_cpu_whose_list_is_unreadable_joins_the_core_its_sibling_names() {
        let half = |cpu: usize| (cpu < 2).then(|| vec![cpu, cpu + 2]);
        assert_eq!(
            core_groups(4, &[0, 1, 2, 3], half),
            vec![vec![0, 2], vec![1, 3]]
        );
    }

    #[test]
    fn wrapped_slots_join_their_cpus_core() {
        assert_eq!(
            core_groups(6, &[0, 1, 2, 3], |cpu| Some(vec![cpu & !1, cpu | 1])),
            vec![vec![0, 1, 4, 5], vec![2, 3]]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_mask_is_within_another_that_has_all_its_cpus() {
        let held = Mask::of(&[1, 2, 70]);
        assert!(Mask::of(&[2, 70]).within(&held));
        assert!(held.within(&held));
        assert!(!Mask::of(&[2, 3]).within(&held));
        assert!(!Mask::of(&[71]).within(&held));
    }
}
