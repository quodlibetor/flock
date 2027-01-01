//! `--event-log`: one JSON line per step of an acquisition, for measuring waits
//! over time.
//!
//! - `requested` — before the first attempt at the lock;
//! - `acquired` — the lock is held, with how long that took;
//! - `refused` — `-n`/`-w` gave up, with how long it waited;
//! - `released` — wrap mode only: the command ended and the lock was let go.
//!
//! Each line stands alone: it repeats who asked and for what. Lines of one
//! acquisition share an `id`.
//!
//! An acquisition may lack its last line. Descriptor mode exits with the lock
//! held, so it never sees the release, and a process killed by a signal writes
//! nothing more. `--status` tells whether such a holder is still there.
//!
//! Advisory, like the holder sidecar: a log that cannot be written is reported
//! once on stderr and changes nothing about the lock or the exit code.

use std::fs::OpenOptions;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;

/// What was asked for; the same on every line of one acquisition.
#[derive(Serialize)]
pub struct Request {
    pub mode: Mode,
    /// None for a plain descriptor whose file cannot be named.
    pub lockfile: Option<PathBuf>,
    pub label: Option<String>,
    pub shared: bool,
    /// None for a plain lock, which has no tokens.
    pub tokens: Option<usize>,
    pub pool: Option<usize>,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// `flock` holds the lock while the command runs.
    Wrap,
    /// The caller holds the lock after `flock` exits, so `ppid` is the holder
    /// unless the caller is itself a wrapper.
    Fd,
}

#[derive(Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Event {
    Requested,
    Acquired {
        waited_ms: u64,
        /// The tokens held, which `--cores` may round up. None for a plain lock.
        held: Option<usize>,
    },
    Refused {
        waited_ms: u64,
    },
    Released {
        waited_ms: u64,
        held_ms: u64,
        held: Option<usize>,
        exit_code: i32,
    },
}

#[derive(Serialize)]
struct Line<'a> {
    v: u32,
    ts_ms: u64,
    flock_version: &'static str,
    id: &'a str,
    pid: u32,
    ppid: Option<u32>,
    cwd: Option<&'a Path>,
    #[serde(flatten)]
    request: &'a Request,
    #[serde(flatten)]
    event: Event,
}

struct Sink {
    path: PathBuf,
    id: String,
    cwd: Option<PathBuf>,
    request: Request,
    /// Set by the first failed write: say it once, then stop trying.
    failed: bool,
}

impl Sink {
    fn write(&mut self, event: Event) {
        if self.failed {
            return;
        }
        let line = Line {
            v: 1,
            ts_ms: now_ms(),
            flock_version: env!("CARGO_PKG_VERSION"),
            id: &self.id,
            pid: std::process::id(),
            ppid: parent_id(),
            cwd: self.cwd.as_deref(),
            request: &self.request,
            event,
        };
        if let Err(err) = append(&self.path, &line) {
            eprintln!("flock: event log {}: {err}", self.path.display());
            self.failed = true;
        }
    }
}

/// An acquisition being logged; does nothing when no log was asked for.
pub struct Acquisition {
    sink: Option<Sink>,
    asked: Instant,
}

impl Acquisition {
    /// Logs `requested`. Call it before the first attempt at the lock.
    pub fn request(log: Option<&Path>, request: Request) -> Self {
        let mut sink = log.map(|path| Sink {
            path: path.to_owned(),
            id: format!("{}-{}", std::process::id(), now_ms()),
            cwd: std::env::current_dir().ok(),
            request,
            failed: false,
        });
        if let Some(sink) = &mut sink {
            sink.write(Event::Requested);
        }
        Self {
            sink,
            asked: Instant::now(),
        }
    }

    pub fn refused(mut self) {
        let waited_ms = millis(self.asked.elapsed());
        if let Some(sink) = &mut self.sink {
            sink.write(Event::Refused { waited_ms });
        }
    }

    /// `held` is the number of tokens held; None for a plain lock.
    pub fn acquired(mut self, held: Option<usize>) -> Holding {
        let waited_ms = millis(self.asked.elapsed());
        let since = Instant::now();
        if let Some(sink) = &mut self.sink {
            sink.write(Event::Acquired { waited_ms, held });
        }
        Holding {
            sink: self.sink,
            since,
            waited_ms,
            held,
        }
    }
}

/// A lock that is held.
pub struct Holding {
    sink: Option<Sink>,
    since: Instant,
    waited_ms: u64,
    held: Option<usize>,
}

impl Holding {
    /// Call it once the lock is let go, so that a slow disk never holds tokens.
    pub fn released(mut self, exit_code: i32) {
        let held_ms = millis(self.since.elapsed());
        if let Some(sink) = &mut self.sink {
            sink.write(Event::Released {
                waited_ms: self.waited_ms,
                held_ms,
                held: self.held,
                exit_code,
            });
        }
    }
}

/// Append one line in a single write, so that lines of processes that share the
/// log do not mix. Opened anew each time, so the log can be renamed away.
fn append(path: &Path, line: &Line) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(line)?;
    bytes.push(b'\n');
    OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)?
        .write_all(&bytes)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, millis)
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(unix)]
fn parent_id() -> Option<u32> {
    Some(std::os::unix::process::parent_id())
}

#[cfg(not(unix))]
fn parent_id() -> Option<u32> {
    None
}
