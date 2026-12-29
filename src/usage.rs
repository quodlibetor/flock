//! Did a holder need the tokens it took, and were they enough?
//!
//! With `--cpus` a token is a CPU, so a holder's weight can be checked against
//! what its work did with them. Wrap mode samples that once a second while the
//! command runs, `--watch` does it for a holder in descriptor mode, and either
//! says so on stderr when the weight looks wrong. It is advice: it never changes
//! what is locked, or the exit code.
//!
//! **Too many** compares the CPUs held with the 95th percentile of the CPUs
//! kept busy, not their mean: a weight has to cover a run's busy stretches. And
//! a run is not blamed for a crowded machine: in a second when its CPUs had
//! almost no time to spare, whoever used it, what it would have used is unknown,
//! so that second counts as needing every CPU.
//!
//! **Too few** is about waiting, not use: a run that fills its CPUs exactly is
//! well weighed. The kernel counts how long each thread was ready to run and had
//! no CPU, and a run is stalling in a second when its threads waited longer than
//! they ran. Who had the CPUs meanwhile tells a weight to raise from processes
//! outside the pool, which no weight helps against.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::proc::{
    Delays, Group, Procs, clock_ticks_per_sec, read_delays, read_procs, ticks_between,
    waited_between,
};

const INTERVAL: Duration = Duration::from_secs(1);
/// Warn below this share of the CPUs held...
const LOW_SHARE: f64 = 0.5;
/// ...when at least this many of them were to spare.
const MIN_SPARE: usize = 4;
/// A second in which the CPUs held were at least this busy is crowded.
const CROWDED_SHARE: f64 = 0.9;
/// Warn when at least this share of the seconds were stalled...
const STALLED_SHARE: f64 = 0.5;
/// ...where a stalled second is one with more waiting than running, and this
/// much of it: a few threads taking turns stall nobody.
const MIN_WAITING: f64 = 1.0;
/// Outside processes are to blame from this share of the CPUs held.
const OUTSIDE_SHARE: f64 = 0.25;

/// One interval's use, in CPUs.
#[derive(Clone, Copy)]
struct Sample {
    /// By the holder's own processes.
    own: f64,
    /// By anybody, on the CPUs held; `None` when it could not be read.
    busy: Option<f64>,
    /// The holder's threads that were ready to run and had no CPU, on average.
    waiting: f64,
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

    fn stalled(self) -> bool {
        self.waiting >= MIN_WAITING && self.waiting > self.own
    }
}

/// A holder whose threads kept waiting for a CPU.
#[derive(Debug, PartialEq)]
pub struct Stalled {
    held: usize,
    /// Seconds sampled, and how many of them were stalled.
    seconds: usize,
    stalled: usize,
    cause: Cause,
}

/// Why, over the stalled seconds. The figures are their means, in CPUs.
#[derive(Debug, PartialEq)]
enum Cause {
    /// Processes that hold none of these CPUs used `used` of them.
    Outside { used: f64 },
    /// Its own work filled them, and was ready to use `wanted`.
    TooFew { wanted: f64 },
    /// They had time to spare, so something else kept its threads off them.
    Limited,
}

fn judge_stall(samples: &[Sample], held: usize) -> Option<Stalled> {
    let stalled: Vec<Sample> = samples.iter().copied().filter(|s| s.stalled()).collect();
    if stalled.is_empty() || (stalled.len() as f64) < STALLED_SHARE * samples.len() as f64 {
        return None;
    }
    let mean = |of: fn(&Sample) -> f64| stalled.iter().map(of).sum::<f64>() / stalled.len() as f64;
    let own = mean(|s| s.own);
    // Its own use is a floor for everybody's; an unread second blames nobody.
    let busy = mean(|s| s.busy.unwrap_or(0.0).max(s.own));
    let outside = busy - own;
    let cause = if busy < CROWDED_SHARE * held as f64 {
        Cause::Limited
    } else if outside >= OUTSIDE_SHARE * held as f64 {
        Cause::Outside { used: outside }
    } else {
        Cause::TooFew {
            wanted: own + mean(|s| s.waiting),
        }
    };
    Some(Stalled {
        held,
        seconds: samples.len(),
        stalled: stalled.len(),
        cause,
    })
}

impl Stalled {
    pub fn message(&self, label: Option<&str>) -> String {
        let held = self.held;
        let why = match self.cause {
            Cause::Outside { used } => format!(
                "processes outside its tokens used about {used:.1} of the {held} CPUs it held"
            ),
            Cause::TooFew { wanted } => format!(
                "it had work for about {wanted:.1} CPUs and held {held}: \
                 give it more --tokens, or fewer workers"
            ),
            Cause::Limited => format!(
                "the {held} CPUs it held had time to spare, so look for a CPU quota \
                 or a narrower CPU affinity"
            ),
        };
        format!(
            "flock: warning: {} kept stalling: in {} of {} samples its threads waited \
             for a CPU longer than they ran; {why}",
            label.unwrap_or("this command"),
            self.stalled,
            self.seconds,
        )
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

/// What the holder and its CPUs had done by one moment.
struct Snapshot {
    at: Instant,
    procs: Procs,
    members: BTreeSet<i32>,
    delays: Delays,
    busy_ticks: Option<u64>,
}

impl Snapshot {
    fn since(&self, was: &Snapshot, hz: f64) -> Sample {
        let elapsed = self.at - was.at;
        let ticks = elapsed.as_secs_f64() * hz;
        let own = ticks_between(&was.procs, &was.members, &self.procs, &self.members);
        let waited = waited_between(&was.delays, &self.delays, elapsed);
        Sample {
            own: own as f64 / ticks,
            busy: was
                .busy_ticks
                .zip(self.busy_ticks)
                .map(|(was, now)| now.saturating_sub(was) as f64 / ticks),
            waiting: waited.as_secs_f64() / elapsed.as_secs_f64(),
        }
    }
}

/// Samples a holding of `cpus` until [`Monitor::finish`].
pub struct Monitor {
    stop: Sender<()>,
    sampler: JoinHandle<Vec<Sample>>,
    started: Instant,
    held: usize,
}

impl Monitor {
    /// Start sampling `root`, the process that holds `cpus`; `None` when the
    /// thread cannot be started, which only costs the advice. `stand_in` is
    /// `--usage-cpu-times`: other processes on the real CPUs are not on it.
    pub fn start(
        root: i32,
        cpus: Vec<usize>,
        online: &[usize],
        stand_in: Option<PathBuf>,
    ) -> Option<Self> {
        let confined_to: &[usize] = if stand_in.is_some() { &[] } else { &cpus };
        let group = Group::new(root, confined_to, online);
        let cpu_times = stand_in.unwrap_or_else(|| "/proc/stat".into());
        let held = cpus.len();
        let (stop, stopped) = mpsc::channel();
        let sampler = thread::Builder::new()
            .name("flock-usage".into())
            .spawn(move || {
                let hz = clock_ticks_per_sec();
                let read = || {
                    let procs = read_procs();
                    let members = group.members(&procs);
                    Snapshot {
                        at: Instant::now(),
                        busy_ticks: busy_ticks(&cpu_times, &cpus),
                        delays: read_delays(&members),
                        procs,
                        members,
                    }
                };
                let mut samples = Vec::new();
                let mut was = read();
                while stopped.recv_timeout(INTERVAL) == Err(RecvTimeoutError::Timeout) {
                    let now = read();
                    samples.push(now.since(&was, hz));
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
    /// least `min_held` and were far too many or too few. A run that kept
    /// waiting for CPUs is never told it could do with fewer.
    pub fn finish(self, min_held: Duration, label: Option<&str>) -> Option<String> {
        let elapsed = self.started.elapsed();
        drop(self.stop);
        let samples = self.sampler.join().ok()?;
        if elapsed < min_held {
            return None;
        }
        judge_stall(&samples, self.held)
            .map(|stalled| stalled.message(label))
            .or_else(|| Some(judge(&samples, self.held)?.message(label, elapsed)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quiet(own: f64) -> Sample {
        Sample {
            own,
            busy: Some(own),
            waiting: 0.0,
        }
    }

    fn waiting(own: f64, busy: f64, waiting: f64) -> Sample {
        Sample {
            own,
            busy: Some(busy),
            waiting,
        }
    }

    fn cause(samples: &[Sample], held: usize) -> Option<Cause> {
        judge_stall(samples, held).map(|s| s.cause)
    }

    #[test]
    fn a_run_with_more_work_than_cpus_is_told_what_it_wanted() {
        let samples = [waiting(12.0, 12.0, 18.0), quiet(3.0)];
        let found = judge_stall(&samples, 12).unwrap();
        assert_eq!(
            found.message(Some("E2E")),
            "flock: warning: E2E kept stalling: in 1 of 2 samples its threads waited \
             for a CPU longer than they ran; it had work for about 30.0 CPUs and held 12: \
             give it more --tokens, or fewer workers"
        );
    }

    #[test]
    fn a_stall_is_blamed_on_whoever_had_the_cpus() {
        let outside = cause(&[waiting(5.0, 12.0, 9.0)], 12);
        assert_eq!(outside, Some(Cause::Outside { used: 7.0 }));
        // Others are there, but left it room.
        let limited = cause(&[waiting(3.0, 6.0, 9.0)], 12);
        assert_eq!(limited, Some(Cause::Limited));
        // /proc/stat lags its own ticks: that is not somebody else's negative use.
        let lagging = cause(&[waiting(12.0, 11.0, 13.0)], 12);
        assert_eq!(lagging, Some(Cause::TooFew { wanted: 25.0 }));
    }

    #[test]
    fn full_cpus_and_passing_stalls_are_not_stalling() {
        assert_eq!(cause(&[waiting(12.0, 12.0, 12.0)], 12), None, "as much");
        assert_eq!(cause(&[waiting(0.1, 0.1, 0.9)], 12), None, "too little");
        let brief = [waiting(12.0, 12.0, 30.0), quiet(1.0), quiet(1.0)];
        assert_eq!(cause(&brief, 12), None, "a third of the run");
        assert_eq!(cause(&[], 12), None, "nothing measured");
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
            waiting: 0.0,
            busy: Some(13.0),
        };
        assert_eq!(judge(&[crowded], 14), None);
        let unknown = Sample {
            own: 1.0,
            waiting: 0.0,
            busy: None,
        };
        assert_eq!(judge(&[unknown], 14), None);
        let shared = Sample {
            own: 1.0,
            waiting: 0.0,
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
