//! Did a holder need the tokens it took?
//!
//! With `--cpus` a token is a CPU, so a holder's weight can be checked against
//! the CPUs its work kept busy. Wrap mode samples that once a second while the
//! command runs, and says so on stderr when it needed far fewer. It is advice:
//! it never changes what is locked, or the exit code.
//!
//! The comparison is with the 95th percentile of the samples, not their mean: a
//! weight has to cover a run's busy stretches. And a run is not blamed for a
//! crowded machine: in a second when its CPUs had almost no time to spare,
//! whoever used it, what it would have used is unknown, so that second counts
//! as needing every CPU.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::proc::{Group, clock_ticks_per_sec, read_procs, ticks_between};

const INTERVAL: Duration = Duration::from_secs(1);
/// Warn below this share of the CPUs held...
const LOW_SHARE: f64 = 0.5;
/// ...when at least this many of them were to spare.
const MIN_SPARE: usize = 4;
/// A second in which the CPUs held were at least this busy is crowded.
const CROWDED_SHARE: f64 = 0.9;

/// One interval's use, in CPUs.
#[derive(Clone, Copy)]
struct Sample {
    /// By the holder's own processes.
    own: f64,
    /// By anybody, on the CPUs held; `None` when it could not be read.
    busy: Option<f64>,
}

impl Sample {
    /// The CPUs the holder could have needed.
    fn need(self, held: usize) -> f64 {
        let held = held as f64;
        match self.busy {
            Some(busy) if busy < CROWDED_SHARE * held => self.own,
            _ => held,
        }
    }
}

/// A holder that needed far fewer CPUs than it held.
#[derive(Debug, PartialEq)]
pub struct Overweight {
    held: usize,
    p95: f64,
    mean: f64,
    enough: usize,
}

fn judge(samples: &[Sample], held: usize) -> Option<Overweight> {
    let mut needs: Vec<f64> = samples.iter().map(|s| s.need(held)).collect();
    needs.sort_by(f64::total_cmp);
    // Nearest rank, so under 20 samples it is the largest.
    let rank = (needs.len() * 95).div_ceil(100);
    let p95 = *needs.get(rank.checked_sub(1)?)?;
    let enough = (p95.ceil() as usize).max(1);
    let overweight = p95 < LOW_SHARE * held as f64 && held.saturating_sub(enough) >= MIN_SPARE;
    overweight.then(|| Overweight {
        held,
        p95,
        mean: samples.iter().map(|s| s.own).sum::<f64>() / samples.len() as f64,
        enough,
    })
}

impl Overweight {
    pub fn message(&self, label: Option<&str>, elapsed: Duration) -> String {
        format!(
            "flock: warning: {} held {} CPUs for {}s but needed about {:.1} \
             (95th percentile; mean {:.1}): --tokens {} would have been enough",
            label.unwrap_or("this command"),
            self.held,
            elapsed.as_secs(),
            self.p95,
            self.mean,
            self.enough,
        )
    }
}

/// Clock ticks each of `cpus` has been busy since boot, summed, from
/// `cpu_times`: `/proc/stat`, or a test's stand-in.
fn busy_ticks(cpu_times: &Path, cpus: &[usize]) -> Option<u64> {
    parse_busy_ticks(&fs::read_to_string(cpu_times).ok()?, cpus)
}

fn parse_busy_ticks(stat: &str, cpus: &[usize]) -> Option<u64> {
    let mut found = 0;
    let mut busy = 0;
    for line in stat.lines() {
        let mut words = line.split_whitespace();
        let cpu = words.next().and_then(|w| w.strip_prefix("cpu"));
        let Some(cpu) = cpu.and_then(|n| n.parse::<usize>().ok()) else {
            continue; // the "cpu" total, or not a CPU's line
        };
        if !cpus.contains(&cpu) {
            continue;
        }
        // user nice system idle iowait irq softirq steal; guest time is in user.
        let ticks: Vec<u64> = words
            .take(8)
            .map(str::parse)
            .collect::<Result<_, _>>()
            .ok()?;
        let [user, nice, system, _idle, _iowait, irq, softirq, steal] = ticks[..] else {
            return None;
        };
        busy += user + nice + system + irq + softirq + steal;
        found += 1;
    }
    (found == cpus.len()).then_some(busy)
}

/// Samples this process's holding of `cpus` until [`Monitor::finish`].
pub struct Monitor {
    stop: Sender<()>,
    sampler: JoinHandle<Vec<Sample>>,
    started: Instant,
    held: usize,
}

impl Monitor {
    /// Start sampling; `None` when the thread cannot be started, which only
    /// costs the advice.
    pub fn start(cpus: Vec<usize>, online: &[usize], cpu_times: PathBuf) -> Option<Self> {
        let group = Group::new(std::process::id().cast_signed(), &cpus, online);
        let held = cpus.len();
        let (stop, stopped) = mpsc::channel();
        let sampler = thread::Builder::new()
            .name("flock-usage".into())
            .spawn(move || {
                let hz = clock_ticks_per_sec();
                let read = || {
                    let procs = read_procs();
                    let members = group.members(&procs);
                    (
                        Instant::now(),
                        procs,
                        members,
                        busy_ticks(&cpu_times, &cpus),
                    )
                };
                let mut samples = Vec::new();
                let mut was = read();
                while stopped.recv_timeout(INTERVAL) == Err(RecvTimeoutError::Timeout) {
                    let now = read();
                    let ticks = (now.0 - was.0).as_secs_f64() * hz;
                    samples.push(Sample {
                        own: ticks_between(&was.1, &was.2, &now.1, &now.2) as f64 / ticks,
                        busy: was
                            .3
                            .zip(now.3)
                            .map(|(was, now)| now.saturating_sub(was) as f64 / ticks),
                    });
                    was = now;
                }
                samples
            })
            .ok()?;
        Some(Monitor {
            stop,
            sampler,
            started: Instant::now(),
            held,
        })
    }

    /// Stop sampling. The warning to print, if the tokens were held for at
    /// least `min_held` and most of them were not needed.
    pub fn finish(self, min_held: Duration, label: Option<&str>) -> Option<String> {
        let elapsed = self.started.elapsed();
        drop(self.stop);
        let samples = self.sampler.join().ok()?;
        if elapsed < min_held {
            return None;
        }
        Some(judge(&samples, self.held)?.message(label, elapsed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quiet(own: f64) -> Sample {
        Sample {
            own,
            busy: Some(own),
        }
    }

    #[test]
    fn a_run_that_needs_few_of_its_cpus_is_overweight() {
        let found = judge(&[quiet(1.0), quiet(4.4), quiet(1.2)], 14).unwrap();
        assert_eq!((found.held, found.p95, found.enough), (14, 4.4, 5));
        assert_eq!(
            found.message(Some("E2E"), Duration::from_secs(61)),
            "flock: warning: E2E held 14 CPUs for 61s but needed about 4.4 \
             (95th percentile; mean 2.2): --tokens 5 would have been enough"
        );
    }

    #[test]
    fn a_run_is_judged_by_its_busy_stretch_not_its_mean() {
        let mut samples = vec![quiet(1.0); 18];
        samples.extend([quiet(11.0); 2]);
        assert_eq!(judge(&samples, 12), None);
        // One second in twenty is not a stretch.
        samples[19] = quiet(1.0);
        assert!(judge(&samples, 12).is_some());
    }

    #[test]
    fn a_small_or_half_used_holding_is_not_overweight() {
        assert_eq!(judge(&[quiet(0.1)], 4), None, "3 to spare");
        assert!(judge(&[quiet(0.1)], 5).is_some(), "4 to spare");
        assert_eq!(judge(&[quiet(8.0)], 16), None, "half used");
        assert_eq!(judge(&[], 16), None, "nothing measured");
    }

    #[test]
    fn a_run_crowded_out_of_its_cpus_is_not_blamed() {
        let crowded = Sample {
            own: 1.0,
            busy: Some(13.0),
        };
        assert_eq!(judge(&[crowded], 14), None);
        let unknown = Sample {
            own: 1.0,
            busy: None,
        };
        assert_eq!(judge(&[unknown], 14), None);
        let shared = Sample {
            own: 1.0,
            busy: Some(9.0),
        };
        assert!(judge(&[shared], 14).is_some());
    }

    #[test]
    fn busy_time_is_everything_but_idle_and_iowait_on_the_cpus_asked_for() {
        let stat = "cpu  9 9 9 9 9 9 9 9 9 9\n\
                    cpu0 1 2 3 100 200 4 5 6 7 8\n\
                    cpu1 1000 0 0 0 0 0 0 0 0 0\n\
                    cpu10 10 0 0 7 0 0 0 0 0 0\n\
                    intr 5\n";
        assert_eq!(parse_busy_ticks(stat, &[0, 10]), Some(21 + 10));
        assert_eq!(parse_busy_ticks(stat, &[0, 2]), None, "CPU 2 is missing");
    }
}
