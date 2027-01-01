//! `flock` — run a command while holding an atomic, OS-managed, death-safe
//! file lock.
//!
//! This is a portable subset of util-linux/discoteq `flock(1)`. The lock is a
//! kernel advisory lock taken through std's `File::lock` family (`flock(2)` on
//! unix, `LockFileEx` on Windows). Two properties matter:
//!
//! - **Atomic / no TOCTOU.** Acquisition is arbitrated by the kernel on the
//!   open file description. There is no observe-then-act window a second waiter
//!   could exploit, so two holders can never both believe they own the lock.
//! - **Death-safe.** The lock lives on the open fd, not on the file's
//!   existence. The kernel releases it the instant the holding fd is closed —
//!   including when the process dies to `SIGKILL`. There is no stale-lock file
//!   to garbage-collect, and we never unlink the lockfile.
//!
//! Two forms, mirroring util-linux `flock(1)`:
//!
//! - **Wrap mode** — `flock [opts] <lockfile> <command> [args…]`: open/create
//!   the lockfile, hold the lock for the child's lifetime, then release.
//! - **Descriptor mode** — `flock [opts] <fd>` (a bare integer, no command):
//!   take the lock on an already-open, inherited descriptor and exit
//!   immediately, leaving the lock held. It survives our exit because the
//!   caller's fd (the shell's `exec 9>>lockfile`) still refers to the same open
//!   file description; `flock(2)` releases only once every fd to that OFD is
//!   closed (shell exit / `SIGKILL`). `-u` releases explicitly. Weighted
//!   (`--tokens`/`--pool`) acquisition works here too, on caller-inherited fds
//!   (`--lock-fd`, plus `--slot-fds` for a `K < N` reader) — see `run_fd_weighted`.

use std::fs::{OpenOptions, TryLockError};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::process::Command as ProcCommand;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::Parser;

mod backfill;
mod cpus;
mod events;
mod holder;
#[cfg(target_os = "linux")]
mod locks;
mod pool;
#[cfg(target_os = "linux")]
mod proc;
#[cfg(target_os = "linux")]
mod status;
#[cfg(target_os = "linux")]
mod usage;
#[cfg(target_os = "linux")]
mod watch;

/// Run a command while holding an OS-managed file lock, or lock an inherited
/// file descriptor.
///
/// Wrap mode — `flock [opts] <lockfile> <command> [args...]`: acquire an
/// advisory lock on <lockfile> (creating it if absent, never truncating or
/// deleting it), run <command> as a child while the lock is held, then release
/// the lock when the child exits and propagate its exit status.
///
/// Descriptor mode — `flock [opts] <fd>` with no command: take the lock on the
/// already-open descriptor <fd> and exit immediately, leaving the lock held via
/// the caller's still-open fd (the `exec 9>>lockfile; flock 9` shell pattern).
/// `flock -u <fd>` releases it.
#[derive(Debug, Parser)]
#[command(name = "flock", version, verbatim_doc_comment)]
// What the weight check can judge: a command confined here, or a watched holder.
#[command(group = clap::ArgGroup::new("judged").args(["cpus", "watch"]))]
struct Opts {
    /// Fail immediately (exit with the conflict code) if the lock is held,
    /// rather than waiting.
    #[arg(short = 'n', long, conflicts_with = "timeout")]
    nonblock: bool,

    /// Wait at most this many seconds for the lock, then fail with the
    /// conflict code. Fractional seconds are allowed.
    #[arg(short = 'w', long, value_name = "SECONDS")]
    timeout: Option<f64>,

    /// Take a shared lock instead of an exclusive one.
    #[arg(short = 's', long, conflicts_with = "exclusive")]
    shared: bool,

    /// Take an exclusive lock (the default; accepted for `flock(1)` parity).
    #[arg(short = 'x', long)]
    exclusive: bool,

    /// Weighted mode: acquire this many tokens from the `--pool` on the
    /// lockfile instead of a plain exclusive lock. `--tokens == --pool` drains
    /// the pool and is exclusive; fewer is a shared reader. Works in wrap mode
    /// (with a command) and descriptor mode (with `--lock-fd`). All callers
    /// sharing a lockfile must pass the same `--pool`.
    #[arg(long, value_name = "K", requires = "pool")]
    tokens: Option<usize>,

    /// Total token-pool size on this lockfile (weighted mode). Requires
    /// `--tokens`.
    #[arg(long, value_name = "N", requires = "tokens")]
    pool: Option<usize>,

    /// Descriptor-mode weighted acquire: the caller's inherited fd on the
    /// lockfile itself (the resource lock). Required for `--tokens`/`--pool`
    /// with no command. See the README's descriptor-mode section.
    #[arg(long, value_name = "FD", requires = "tokens")]
    lock_fd: Option<i32>,

    /// Descriptor-mode weighted reader (`--tokens` < `--pool`): the caller's
    /// inherited fds on the `N` slot files (`<lockfile>.slots/00`..), in slot
    /// order. Accepts an inclusive range `FIRST-LAST` or a comma list
    /// `A,B,C`; must supply exactly `--pool` descriptors. Omit for a full-pool
    /// writer (`--tokens == --pool`), which takes no slots.
    #[arg(long, value_name = "SPEC", requires = "lock_fd")]
    slot_fds: Option<String>,

    /// Weighted mode, Linux only: a token is a CPU. Slot `i` is the machine's
    /// `i`-th online CPU, and a reader (`--tokens` < `--pool`) is confined to
    /// the CPUs of the slots it holds, so holders run on disjoint CPUs and a
    /// runner that sizes itself to the CPUs it may use sizes itself to its
    /// tokens. Wrap mode runs the command confined; descriptor mode prints the
    /// CPUs (a cpulist, as `taskset -c` takes) on a second stdout line for the
    /// caller to confine itself. A full-pool writer is not confined. Give it
    /// with `--pool` equal to the machine's CPU count.
    #[arg(long, requires = "tokens")]
    cpus: bool,

    /// With `--cpus`: a reader takes whole physical cores, every slot whose CPU
    /// shares a core with one it holds, so no other holder runs on a sibling
    /// thread of its CPUs. `--tokens` is rounded up to whole cores. A CPU whose
    /// topology cannot be read is a core of its own, so on a machine without
    /// SMT this is plain `--cpus`.
    #[arg(long, requires = "cpus")]
    cores: bool,

    /// With `--cpus`, wrap mode: don't warn when the command needed far fewer
    /// CPUs than it held, or kept waiting for more. For a weight that stands
    /// for something other than CPU, such as memory.
    #[arg(long, requires = "cpus")]
    no_usage_warning: bool,

    /// With `--cpus` in wrap mode, or `--watch`: warn about the weight only when
    /// the tokens were held at least this many seconds.
    #[arg(
        long,
        value_name = "SECONDS",
        default_value_t = 30.0,
        requires = "judged"
    )]
    usage_warning_after: f64,

    /// For tests: judge the weight on a machine nobody else uses, whose
    /// `/proc/stat` is this file. Real processes confined to the same CPUs are
    /// not counted, and a file that never changes is a machine never crowded.
    #[arg(long, value_name = "PATH", requires = "judged", hide = true)]
    usage_cpu_times: Option<PathBuf>,

    /// Exit code to use when `-n`/`-w` cannot acquire the lock.
    #[arg(
        short = 'E',
        long = "conflict-exit-code",
        value_name = "N",
        default_value_t = 1
    )]
    conflict_exit_code: i32,

    /// Human-readable label recorded in the holder sidecar so a waiter can
    /// report who holds the lock.
    #[arg(long, value_name = "TEXT")]
    label: Option<String>,

    /// Append a JSON line to this file when the lock is asked for, taken,
    /// refused and (wrap mode) released, with how long it was waited for and
    /// held. A log that cannot be written never fails the run.
    #[arg(long, value_name = "PATH", env = "FLOCK_EVENT_LOG")]
    event_log: Option<PathBuf>,

    /// Drop a lock held on an inherited descriptor (descriptor mode only):
    /// `flock -u <fd>`.
    #[arg(short = 'u', long)]
    unlock: bool,

    /// Watch a descriptor-mode holder instead of locking anything: <target> is
    /// its pid, and CPUS the list `--cpus` printed for it. Warns on stderr, as
    /// wrap mode does by itself, when the holder needed far fewer CPUs than
    /// those or kept waiting for more. Stops when its stdin ends or the holder
    /// exits, so give it a pipe and close that on release. Linux only.
    #[arg(
        long,
        value_name = "CPUS",
        conflicts_with_all = [
            "nonblock", "timeout", "shared", "exclusive", "tokens", "pool",
            "lock_fd", "slot_fds", "cores", "no_usage_warning", "unlock",
            "verbose", "conflict_exit_code", "status", "json", "idle_after",
            "sample",
        ]
    )]
    watch: Option<String>,

    /// Report the token pool on <lockfile> instead of locking anything: who
    /// holds its tokens, who is allocating, who waits, and whether a holder
    /// has stalled while holding tokens. Takes no lock and opens none of the
    /// pool's files, so it answers while the pool is wedged. Linux only.
    /// Exits 3 when a holder is idle (see --idle-after), 0 otherwise.
    #[arg(
        long,
        conflicts_with_all = [
            "nonblock", "timeout", "shared", "exclusive", "tokens", "pool",
            "lock_fd", "slot_fds", "cpus", "cores", "no_usage_warning",
            "usage_warning_after", "usage_cpu_times", "unlock", "label",
        ]
    )]
    status: bool,

    /// With --status: print JSON instead of text.
    #[arg(long, requires = "status")]
    json: bool,

    /// With --status: a holder up at least this many seconds whose processes
    /// use no CPU over the sample is flagged idle.
    #[arg(
        long,
        value_name = "SECONDS",
        default_value_t = 900.0,
        requires = "status"
    )]
    idle_after: f64,

    /// With --status: how long to watch holders' CPU use, in seconds. 0
    /// skips the sample, and with it the idle check.
    #[arg(
        long,
        value_name = "SECONDS",
        default_value_t = 2.0,
        requires = "status"
    )]
    sample: f64,

    /// Log lock waiting/acquisition to stderr.
    #[arg(short = 'v', long)]
    verbose: bool,

    /// Lock target: a file path (wrap mode, created if absent and never
    /// truncated or unlinked) when a command follows, or a bare integer file
    /// descriptor (descriptor mode) when no command follows.
    target: String,

    /// Command to run while the lock is held, plus its arguments. Omit it to
    /// use descriptor mode on <target>.
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        num_args = 0..,
        value_name = "COMMAND"
    )]
    command: Vec<String>,
}

fn main() {
    let opts = Opts::parse();
    let code = match run(opts) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("flock: {err:#}");
            EXIT_INTERNAL_ERROR
        }
    };
    std::process::exit(code);
}

/// Exit code when flock itself (not the child) fails in an unexpected way.
const EXIT_INTERNAL_ERROR: i32 = 125;
/// Exit code when the command is found but cannot be executed (mirrors sh).
const EXIT_CANNOT_EXECUTE: i32 = 126;
/// Exit code when the command cannot be found (mirrors sh).
const EXIT_COMMAND_NOT_FOUND: i32 = 127;

fn run(opts: Opts) -> Result<i32> {
    if opts.status {
        if !opts.command.is_empty() {
            bail!("--status takes a lockfile and no command");
        }
        return run_status(&opts);
    }
    if let Some(cpus) = &opts.watch {
        if !opts.command.is_empty() {
            bail!("--watch takes the holder's pid and no command");
        }
        return run_watch(&opts, cpus);
    }
    // Disambiguation matches util-linux: a bare integer with no command is a
    // descriptor to lock; anything with a trailing command is wrap mode (so a
    // file literally named "9" is lockable as `flock 9 <command>`).
    if opts.command.is_empty() {
        if opts.tokens.is_some() {
            if opts.unlock {
                // A weighted descriptor pool is released the same way any
                // descriptor lock is: by closing the fds (shell exit) or a
                // plain `flock -u <fd>` on each held descriptor. There is no
                // token bookkeeping to undo, so `-u` needs no `--tokens`.
                bail!(
                    "release a weighted descriptor pool by closing the fds, or run \
                     `flock -u <fd>` on each held descriptor (main + each slot); \
                     -u does not take --tokens"
                );
            }
            return run_fd_weighted(&opts);
        }
        run_fd_mode(&opts)
    } else {
        if opts.unlock {
            bail!("-u/--unlock is only valid in descriptor mode (no command)");
        }
        if opts.lock_fd.is_some() || opts.slot_fds.is_some() {
            bail!("--lock-fd/--slot-fds are descriptor-mode only (no command)");
        }
        run_wrap_mode(&opts)
    }
}

#[cfg(target_os = "linux")]
fn run_status(opts: &Opts) -> Result<i32> {
    let secs = |name: &str, value: f64| -> Result<Duration> {
        Duration::try_from_secs_f64(value)
            .map_err(|_| anyhow::anyhow!("--{name} must be a number of seconds, 0 or more"))
    };
    let status_opts = status::Options {
        idle_after: secs("idle-after", opts.idle_after)?,
        sample: secs("sample", opts.sample)?,
        json: opts.json,
    };
    status::run(Path::new(&opts.target), &status_opts)
}

#[cfg(not(target_os = "linux"))]
fn run_status(_opts: &Opts) -> Result<i32> {
    bail!("--status reads /proc and is only supported on Linux");
}

#[cfg(target_os = "linux")]
fn run_watch(opts: &Opts, cpus: &str) -> Result<i32> {
    watch::run(watch::Options {
        pid: opts
            .target
            .parse()
            .with_context(|| format!("--watch takes the holder's pid; got {:?}", opts.target))?,
        cpus: cpus::parse_list(cpus).context("parsing --watch's CPUs")?,
        label: opts.label.clone(),
        warn_after: usage_warning_after(opts)?,
        cpu_times: opts.usage_cpu_times.clone(),
    })?;
    Ok(0)
}

#[cfg(not(target_os = "linux"))]
fn run_watch(_opts: &Opts, _cpus: &str) -> Result<i32> {
    bail!("--watch reads /proc and is only supported on Linux");
}

fn usage_warning_after(opts: &Opts) -> Result<Duration> {
    Duration::try_from_secs_f64(opts.usage_warning_after)
        .map_err(|_| anyhow::anyhow!("--usage-warning-after must be a number of seconds"))
}

/// Wrap mode: hold a lock on `<lockfile>` for the child command's lifetime.
/// Plain exclusive by default; weighted (`--tokens`/`--pool`) when asked.
fn run_wrap_mode(opts: &Opts) -> Result<i32> {
    let lockfile = Path::new(&opts.target);
    let file = open_lockfile(lockfile)
        .with_context(|| format!("opening lock file {}", lockfile.display()))?;

    if let (Some(tokens), Some(pool)) = (opts.tokens, opts.pool) {
        return run_wrap_weighted(opts, lockfile, file, tokens, pool);
    }
    run_wrap_exclusive(opts, lockfile, file)
}

/// Plain exclusive wrap mode — the original behaviour, unchanged.
fn run_wrap_exclusive(opts: &Opts, lockfile: &Path, file: std::fs::File) -> Result<i32> {
    let started = Instant::now();
    let asked = log_request(opts, events::Mode::Wrap, Some(lockfile), opts.shared);
    let desc = lockfile.display().to_string();
    let acquired = acquire(&file, opts, &desc, Some(lockfile)).context("acquiring lock")?;
    if !acquired {
        // `flock(1)` is silent on a failed `-n`/`-w`; only speak when asked.
        if opts.verbose {
            match holder::read(lockfile) {
                Some(info) => eprintln!("flock: failed to acquire lock (held by {info})"),
                None => eprintln!("flock: failed to acquire lock"),
            }
        }
        asked.refused();
        return Ok(opts.conflict_exit_code);
    }
    if opts.verbose {
        eprintln!(
            "flock: acquired lock after {:.3}s",
            started.elapsed().as_secs_f64()
        );
    }

    // The lock is held as long as `file` is alive. The sidecar is purely
    // diagnostic and is dropped (removed) at the end of this scope, before the
    // lock's fd is closed. Neither is on the mutual-exclusion path.
    let holder = holder::write(lockfile, opts.label.as_deref(), opts.shared);
    let holding = asked.acquired(None);

    let code = run_child(opts);

    drop(holder); // sidecar removed
    drop(file); // then the lock released
    holding.released(code);
    Ok(code)
}

/// Weighted wrap mode — acquire `tokens` of a `pool` (see `pool.rs`), run the
/// child while holding them, then release. `tokens == pool` is exclusive.
fn run_wrap_weighted(
    opts: &Opts,
    lockfile: &Path,
    file: std::fs::File,
    tokens: usize,
    pool: usize,
) -> Result<i32> {
    if pool == 0 {
        bail!("--pool must be at least 1");
    }
    if tokens == 0 || tokens > pool {
        bail!("--tokens must be between 1 and --pool ({pool}); got {tokens}");
    }
    if opts.cpus {
        cpus::online()?; // refuse up front, before taking anything, where --cpus cannot work
    }
    let usage_warning_after = usage_warning_after(opts)?;

    let started = Instant::now();
    let blocking = pool::Blocking::from_opts(opts.nonblock, opts.timeout);
    let slots = pool_slots(opts, pool)?;
    let asked = log_request(opts, events::Mode::Wrap, Some(lockfile), tokens < pool);
    let held = pool::acquire(lockfile, file, tokens, &slots, blocking, opts.verbose)
        .context("acquiring weighted lock")?;
    let Some(held) = held else {
        if opts.verbose {
            match holder::read(lockfile) {
                Some(info) => {
                    eprintln!("flock: failed to acquire {tokens}/{pool} tokens (held by {info})")
                }
                None => eprintln!("flock: failed to acquire {tokens}/{pool} tokens"),
            }
        }
        asked.refused();
        return Ok(opts.conflict_exit_code);
    };
    let got = tokens_held(&held.slots, tokens);
    let holding = asked.acquired(Some(got));
    if opts.verbose {
        eprintln!(
            "flock: acquired {got}/{pool} tokens after {:.3}s",
            started.elapsed().as_secs_f64()
        );
    }

    // A reader (tokens < pool) holds the resource lock shared; a full-pool
    // writer holds it exclusive. Record that in the diagnostic sidecar.
    let _holder = holder::write(lockfile, opts.label.as_deref(), tokens < pool);

    // The CPUs the command is confined to and the online ones, when it is.
    let mut confined_to = None;
    if opts.cpus && !held.slots.is_empty() {
        // The child inherits this thread's affinity. A confinement that fails
        // (a cpuset that excludes the slots' CPUs) leaves the run unconfined
        // rather than refused: the tokens are still held and counted.
        let confined = cpus::online().and_then(|online| {
            let mine = cpus::for_slots(&held.slots, &online);
            cpus::confine(&mine).map(|()| (mine, online))
        });
        match confined {
            Ok((mine, online)) => {
                if opts.verbose {
                    eprintln!("flock: running on CPUs {}", cpus::format_list(&mine));
                }
                confined_to = Some((mine, online));
            }
            Err(err) => eprintln!("flock: running unconfined: {err:#}"),
        }
    }

    let code = run_watched(opts, confined_to, usage_warning_after);

    // Same order as run_wrap_exclusive: remove the sidecar BEFORE releasing the
    // tokens. The sidecar is advisory-only, but releasing first would open a
    // window where a successor acquires the freed tokens and writes its own
    // sidecar, which our Guard drop would then delete — briefly hiding a live
    // run from -v/reaper reporting. Dropping in this explicit order (not by
    // scope end) keeps the intent obvious.
    drop(_holder); // sidecar removed
    drop(held); // then release every token fd (the kernel would too, on death)
    holding.released(code);
    Ok(code)
}

/// Run the child, and warn on stderr if it needed far fewer CPUs than the ones
/// it was confined to, or kept waiting for more. A command that was not
/// confined is not judged: its tokens count something else, or it has the whole
/// box.
#[cfg(target_os = "linux")]
fn run_watched(
    opts: &Opts,
    confined_to: Option<(Vec<usize>, Vec<usize>)>,
    warn_after: Duration,
) -> i32 {
    let monitor = confined_to
        .filter(|_| !opts.no_usage_warning)
        .and_then(|(mine, online)| {
            let root = std::process::id().cast_signed();
            usage::Monitor::start(root, mine, &online, opts.usage_cpu_times.clone())
        });
    let code = run_child(opts);
    if let Some(warning) = monitor.and_then(|m| m.finish(warn_after, opts.label.as_deref())) {
        eprintln!("{warning}");
    }
    code
}

#[cfg(not(target_os = "linux"))]
fn run_watched(
    opts: &Opts,
    _confined_to: Option<(Vec<usize>, Vec<usize>)>,
    _warn_after: Duration,
) -> i32 {
    run_child(opts)
}

/// Logs that the lock is asked for, when there is an `--event-log`.
fn log_request(
    opts: &Opts,
    mode: events::Mode,
    lockfile: Option<&Path>,
    shared: bool,
) -> events::Acquisition {
    let request = events::Request {
        mode,
        // One lock has one name in the log, wherever it was asked for from.
        lockfile: lockfile.map(|p| std::path::absolute(p).unwrap_or_else(|_| p.to_owned())),
        label: opts.label.clone(),
        shared,
        tokens: opts.tokens,
        pool: opts.pool,
    };
    events::Acquisition::request(opts.event_log.as_deref(), request)
}

/// The tokens a run holds: a writer holds no slots, and a `--cores` reader may
/// hold more than it asked for.
fn tokens_held(slots: &[usize], asked: usize) -> usize {
    if slots.is_empty() { asked } else { slots.len() }
}

/// The file behind an inherited descriptor, where the system can tell.
#[cfg(unix)]
fn path_of_fd(fd: i32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/self/fd/{fd}")).ok()
}

/// The groups the pool's slots are taken in: a physical core's with `--cores`,
/// one slot each otherwise.
fn pool_slots(opts: &Opts, pool: usize) -> Result<pool::Slots> {
    if opts.cores {
        let groups = cpus::core_groups(pool, &cpus::online()?, cpus::siblings);
        Ok(pool::Slots::cores(groups))
    } else {
        Ok(pool::Slots::single(pool))
    }
}

/// Spawn the child command and map its outcome to the exit code `flock` should
/// return. Shared by every wrap-mode path.
fn run_child(opts: &Opts) -> i32 {
    match ProcCommand::new(&opts.command[0])
        .args(&opts.command[1..])
        .status()
    {
        Ok(status) => exit_code_of(status),
        Err(err) => {
            eprintln!("flock: {}: {}", opts.command[0], err);
            match err.kind() {
                ErrorKind::NotFound => EXIT_COMMAND_NOT_FOUND,
                ErrorKind::PermissionDenied => EXIT_CANNOT_EXECUTE,
                _ => EXIT_CANNOT_EXECUTE,
            }
        }
    }
}

/// Descriptor mode: lock (or, with `-u`, unlock) an inherited fd, then return.
///
/// The lock is taken on the borrowed descriptor and left held; it persists past
/// our exit because the caller still holds an fd to the same open file
/// description. We wrap the fd in `ManuallyDrop<File>` so `File::drop` never
/// `close(2)`s the caller's descriptor. (Even a stray close wouldn't release the
/// lock while the caller's fd is open — `flock(2)` is per-OFD — but borrowing
/// without owning is the correct model and avoids surprising the caller.)
#[cfg(unix)]
fn run_fd_mode(opts: &Opts) -> Result<i32> {
    use std::mem::ManuallyDrop;
    use std::os::unix::io::FromRawFd as _;

    let fd: i32 = opts.target.parse().map_err(|_| {
        anyhow::anyhow!(
            "expected a command after the lock target, or a bare integer file \
             descriptor for descriptor mode; got {:?}",
            opts.target
        )
    })?;

    // SAFETY: we borrow an fd the caller passed us. ManuallyDrop keeps
    // `File::drop` from closing it; we never read/write it, only lock it.
    let file = ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(fd) });

    if opts.unlock {
        file.unlock()
            .with_context(|| format!("unlocking fd {fd}"))?;
        if opts.verbose {
            eprintln!("flock: released lock on fd {fd}");
        }
        return Ok(0);
    }

    let desc = format!("fd {fd}");
    let asked = log_request(
        opts,
        events::Mode::Fd,
        path_of_fd(fd).as_deref(),
        opts.shared,
    );
    let acquired =
        acquire(&file, opts, &desc, None).with_context(|| format!("acquiring lock on fd {fd}"))?;
    if !acquired {
        if opts.verbose {
            eprintln!("flock: failed to acquire lock on fd {fd}");
        }
        asked.refused();
        return Ok(opts.conflict_exit_code);
    }
    asked.acquired(None);
    if opts.verbose {
        eprintln!("flock: acquired lock on fd {fd}");
    }
    // Return with the lock held. `file` is ManuallyDrop, so leaving this scope
    // does not close the caller's descriptor; the lock lives on until the
    // caller's fd closes (shell exit / SIGKILL) or `flock -u <fd>` runs.
    Ok(0)
}

#[cfg(not(unix))]
fn run_fd_mode(_opts: &Opts) -> Result<i32> {
    bail!("descriptor lock mode is only supported on unix");
}

/// Descriptor-mode weighted acquire: `flock --tokens K --pool N --lock-fd <fd>
/// [--slot-fds <spec>] <lockfile>` with no command. The `<lockfile>` positional
/// names the pool (so `.intent`/`.alloc`/`.slots` are found next to it, exactly
/// as in wrap mode — the two modes interoperate on one pool); the caller's
/// inherited fds carry the locks that must outlive us. Returns with those locks
/// held; the caller releases by closing the fds or `flock -u <fd>` per fd.
fn run_fd_weighted(opts: &Opts) -> Result<i32> {
    if opts.cpus {
        cpus::online()?; // refuse up front, before taking anything, where --cpus cannot work
    }
    let (tokens, pool) = (
        opts.tokens.expect("run_fd_weighted requires --tokens"),
        opts.pool.expect("--tokens requires --pool"),
    );
    if pool == 0 {
        bail!("--pool must be at least 1");
    }
    if tokens == 0 || tokens > pool {
        bail!("--tokens must be between 1 and --pool ({pool}); got {tokens}");
    }
    let Some(lock_fd) = opts.lock_fd else {
        bail!(
            "weighted descriptor mode needs --lock-fd <fd> (the caller's inherited \
             fd on the lockfile); see the README's descriptor-mode section"
        );
    };

    // A writer drains the whole pool via the exclusive main lock and takes no
    // slots; a reader needs exactly `pool` inherited slot fds.
    let slot_fds = match (&opts.slot_fds, tokens == pool) {
        (Some(_), true) => {
            bail!("a full-pool writer (--tokens == --pool) takes no slots; omit --slot-fds")
        }
        (Some(spec), false) => {
            let fds =
                parse_fd_spec(spec).with_context(|| format!("parsing --slot-fds {spec:?}"))?;
            if fds.len() != pool {
                bail!(
                    "--slot-fds must list exactly --pool ({pool}) descriptors; got {}",
                    fds.len()
                );
            }
            fds
        }
        (None, false) => bail!(
            "a weighted reader (--tokens < --pool) needs --slot-fds listing the \
             caller's inherited fds on the {pool} slot files"
        ),
        (None, true) => Vec::new(),
    };

    let lockfile = Path::new(&opts.target);
    let started = Instant::now();
    let blocking = pool::Blocking::from_opts(opts.nonblock, opts.timeout);
    let slots = pool_slots(opts, pool)?;
    let asked = log_request(opts, events::Mode::Fd, Some(lockfile), tokens < pool);
    let held = pool::acquire_fd(
        lockfile,
        lock_fd,
        &slot_fds,
        tokens,
        &slots,
        blocking,
        opts.verbose,
    )
    .context("acquiring weighted lock on inherited descriptors")?;

    let Some(indices) = held else {
        if opts.verbose {
            eprintln!("flock: failed to acquire {tokens}/{pool} tokens on inherited fds");
        }
        asked.refused();
        return Ok(opts.conflict_exit_code);
    };
    let got = tokens_held(&indices, tokens);
    asked.acquired(Some(got));

    // Report the slot fds we locked so the caller knows which descriptors now
    // carry tokens (the un-listed slot fds it opened are still free and can be
    // closed). A writer holds only the main fd, so it prints nothing here.
    if !indices.is_empty() {
        let held_fds: Vec<String> = indices.iter().map(|&i| slot_fds[i].to_string()).collect();
        println!("{}", held_fds.join(" "));
        // With `--cpus`, the CPUs those slots stand for, for the caller to
        // confine itself to (it holds the tokens; we are about to exit).
        if opts.cpus {
            let online = cpus::online()?;
            println!("{}", cpus::format_list(&cpus::for_slots(&indices, &online)));
        }
    }
    if opts.verbose {
        eprintln!(
            "flock: acquired {got}/{pool} tokens on inherited fds after {:.3}s",
            started.elapsed().as_secs_f64()
        );
    }
    // Return with the locks held on the caller's inherited fds. They persist
    // until the caller closes those fds (shell exit / SIGKILL) or unlocks them.
    Ok(0)
}

/// Parse a `--slot-fds` spec: an inclusive range `FIRST-LAST` (e.g. `10-25`) or
/// a comma list `A,B,C`. Both forms yield the fd numbers in the order a reader
/// should treat as slot 0, slot 1, … A range is the ergonomic form for the
/// shell helper (`--slot-fds 10-$((10 + N - 1))`).
fn parse_fd_spec(spec: &str) -> Result<Vec<i32>> {
    let spec = spec.trim();
    if let Some((first, last)) = spec.split_once('-') {
        let first: i32 = first
            .trim()
            .parse()
            .with_context(|| format!("range start {first:?} is not an integer"))?;
        let last: i32 = last
            .trim()
            .parse()
            .with_context(|| format!("range end {last:?} is not an integer"))?;
        if last < first {
            bail!("range end {last} is below its start {first}");
        }
        return Ok((first..=last).collect());
    }
    spec.split(',')
        .map(|s| {
            s.trim()
                .parse::<i32>()
                .with_context(|| format!("{s:?} is not an integer fd"))
        })
        .collect()
}

/// Open (or create) the lock file. Never truncates it: the file is just an
/// inode to hang the kernel lock on, and truncating it would race with other
/// holders. Falls back to read-only if the path can't be opened writable
/// (e.g. a read-only filesystem or a directory used purely as a lock target).
pub(crate) fn open_lockfile(path: &Path) -> io::Result<std::fs::File> {
    // `truncate(false)` is load-bearing: the lockfile is just an inode to hang
    // the kernel lock on. Truncating it on open would both discard any holder
    // content and race with concurrent openers.
    match OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
    {
        Ok(file) => Ok(file),
        Err(_) => OpenOptions::new().read(true).open(path),
    }
}

/// Try to take the lock according to the blocking policy in `opts`.
///
/// `desc` describes the lock target for `-v` messages; `holder_path`, when set
/// (wrap mode), lets a verbose wait report the sidecar's holder.
///
/// Returns `Ok(true)` when the lock is held, `Ok(false)` when it could not be
/// acquired under `-n`/`-w`, and `Err` only on an unexpected lock error.
fn acquire(
    file: &std::fs::File,
    opts: &Opts,
    desc: &str,
    holder_path: Option<&Path>,
) -> Result<bool> {
    // A cheap non-blocking attempt first: it satisfies `-n`, gives `-w` a
    // fast path, and lets the common uncontended case skip the helper thread.
    match try_lock(file, opts.shared)? {
        true => return Ok(true),
        false if opts.nonblock => return Ok(false),
        false => {}
    }

    let Some(timeout) = opts.timeout else {
        // Block indefinitely on this thread.
        if opts.verbose {
            eprint_waiting(desc, holder_path);
        }
        blocking_lock(file, opts.shared)?;
        return Ok(true);
    };

    if timeout <= 0.0 {
        return Ok(false);
    }
    if opts.verbose {
        eprint_waiting(desc, holder_path);
    }
    lock_with_timeout(file, opts.shared, Duration::from_secs_f64(timeout))
}

/// One non-blocking lock attempt. `Ok(false)` means "held by someone else".
///
/// std's `try_lock`/`try_lock_shared` distinguish contention
/// (`TryLockError::WouldBlock`) from a genuine I/O failure
/// (`TryLockError::Error`); only the former is a lock conflict.
pub(crate) fn try_lock(file: &std::fs::File, shared: bool) -> Result<bool> {
    let res = if shared {
        file.try_lock_shared()
    } else {
        file.try_lock()
    };
    match res {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(err)) => Err(err.into()),
    }
}

pub(crate) fn blocking_lock(file: &std::fs::File, shared: bool) -> Result<()> {
    if shared {
        file.lock_shared()?
    } else {
        file.lock()?
    }
    Ok(())
}

/// Block up to `timeout` for the lock by doing a blocking acquire on a helper
/// thread and waiting on it with a deadline.
///
/// A blocking lock cannot be cancelled from another thread, so on timeout we
/// abandon the helper: `main` returns the conflict code and the process exits,
/// which closes the fd and releases anything the helper may have raced to grab.
/// Because the lock lives on the fd, no lock can leak past our exit.
pub(crate) fn lock_with_timeout(
    file: &std::fs::File,
    shared: bool,
    timeout: Duration,
) -> Result<bool> {
    // The helper needs the same open file description. `try_clone` dups the fd;
    // std documents that the lock is shared across dups and released only once
    // this file and every dup are closed — both fds are dropped before this
    // process exits, so the lock still frees.
    let helper_file = file
        .try_clone()
        .context("cloning lock fd for timeout wait")?;
    let (tx, rx) = mpsc::channel();
    let builder = thread::Builder::new().name("flock-wait".into());
    builder
        .spawn(move || {
            let res = if shared {
                helper_file.lock_shared()
            } else {
                helper_file.lock()
            };
            // If the receiver already timed out, this send just fails; the
            // helper_file drops here and its dup fd closes.
            let _ = tx.send(res);
        })
        .context("spawning lock wait thread")?;

    match rx.recv_timeout(timeout) {
        Ok(Ok(())) => Ok(true),
        Ok(Err(err)) => Err(err.into()),
        Err(RecvTimeoutError::Timeout) => Ok(false),
        Err(RecvTimeoutError::Disconnected) => Ok(false),
    }
}

fn eprint_waiting(desc: &str, holder_path: Option<&Path>) {
    match holder_path.and_then(holder::read) {
        Some(info) => eprintln!("flock: waiting for lock on {desc} (held by {info})"),
        None => eprintln!("flock: waiting for lock on {desc}"),
    }
}

/// Map a child's exit status to the code flock should exit with. On unix a
/// signalled child yields 128 + signum, matching a shell.
fn exit_code_of(status: std::process::ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt as _;
        if let Some(sig) = status.signal() {
            return 128 + sig;
        }
    }
    EXIT_CANNOT_EXECUTE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_code_uses_child_code() {
        // We can't easily fabricate an ExitStatus, so exercise the code path
        // via a real short-lived process.
        let status = ProcCommand::new("sh")
            .args(["-c", "exit 42"])
            .status()
            .unwrap();
        assert_eq!(exit_code_of(status), 42);
    }

    #[cfg(unix)]
    #[test]
    fn exit_code_maps_signal() {
        let status = ProcCommand::new("sh")
            .args(["-c", "kill -TERM $$"])
            .status()
            .unwrap();
        assert_eq!(exit_code_of(status), 128 + 15);
    }
}
