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

use anyhow::{Context, Result, bail};

/// The CPUs slot `indices` stand for, sorted and without repeats.
pub fn for_slots(indices: &[usize], online: &[usize]) -> Vec<usize> {
    let mut cpus: Vec<usize> = indices.iter().map(|&i| online[i % online.len()]).collect();
    cpus.sort_unstable();
    cpus.dedup();
    cpus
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
}
