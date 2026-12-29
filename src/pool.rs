//! Weighted reader/writer acquisition — the `--tokens K --pool N` mode.
//!
//! This layers a *counting* semaphore on top of the exclusive lock the tool
//! already provides, without giving up any of its guarantees (atomicity,
//! death-safety, no stale-file GC). A caller asks for `K` tokens out of a pool
//! of `N`; `K < N` is a shared *reader* (several fit side by side, up to `N`
//! tokens total), and `K == N` is a *writer* that drains the whole pool and is
//! therefore exclusive. The point is to serialize a shared machine by *load*
//! instead of by "any command at all".
//!
//! ## Files, all derived from the one lockfile path the caller passes
//!
//! - **`<lockfile>`** — the *interop + resource* lock. A reader holds it
//!   `shared` for its whole run; a writer holds it `exclusive`. This is the
//!   single boundary a *legacy* plain-`flock <lockfile>` holder (which knows
//!   nothing of tokens) still respects: its exclusive lock blocks every token
//!   holder, and every token holder's shared lock blocks it. Interop is
//!   entirely carried here, so old and new binaries stay mutually exclusive
//!   on the same lockfile. Exclusive, not fair: a legacy holder never takes
//!   the gate below, so a reader stream starves it (the README says so).
//! - **`<lockfile>.intent`** — the *entry gate*, an exclusive mutex taken
//!   briefly by a reader (to pass through) and held for wait+run by a writer.
//!   A writer holding it stops *new* readers before they can take the resource
//!   lock, so the resource drains and the writer is not starved by a reader
//!   stream. (See the note on why this gate is exclusive, not shared, below.)
//! - **`<lockfile>.alloc`** — an internal *allocator* mutex held while a
//!   reader hunts for its `K` free slots, waiting included, so slot allocation
//!   is atomic and two readers can never deadlock each grabbing a disjoint
//!   partial set. Waiting readers are therefore served one at a time, except
//!   for the ones the reader at the head can let past without being delayed:
//! - **`<lockfile>.backfill`** — the head's offer of the slots it can spare, and
//!   the lock that guards it. See [`crate::backfill`].
//! - **`<lockfile>.slots/NN`** — the pool itself: `N` slot files, each an
//!   exclusive `flock`. A `K`-token reader holds `K` distinct slot fds for its
//!   run; the count of taken slots *is* the pool's occupancy. The slots come in
//!   *groups* the allocator takes whole or not at all: one slot each, or with
//!   `--cores` the slots of one physical core (`cpus::core_groups`), so a
//!   reader's `K` is rounded up to whole groups. A writer takes no
//!   slots — its exclusive hold on the resource lock already excludes readers.
//!
//! ## Why the gate is exclusive, not shared
//!
//! `flock(2)` gives no writer preference: a continuous stream of *shared*
//! lockers can keep a lock perpetually in shared state and starve an
//! *exclusive* waiter forever. So a gate that readers took *shared* would not,
//! on its own, guarantee the writer ever acquires. Making the gate a plain
//! exclusive mutex that every entrant holds *briefly* removes the pathology:
//! the gate is never continuously held, so the writer wins it in bounded time,
//! and while the writer holds it no new reader can pass. Readers still run
//! concurrently — they release the gate before running — so nothing is lost.
//!
//! ## Death-safety
//!
//! Every lock above lives on an open fd. In wrap mode ([`acquire`]) that fd is
//! held by this `flock` process for the child's lifetime; in descriptor mode
//! ([`acquire_fd`]) the load-bearing fds (main + slots) are the *caller's*
//! inherited descriptors and the tokens ride those past our exit. Either way, on
//! any exit of the holder — including `SIGKILL` — the kernel closes the fds and
//! releases every token, with no stale-file cleanup. Same guarantee as exclusive
//! mode, extended to each slot.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::backfill::{self, Offer};
use crate::{blocking_lock, lock_with_timeout, open_lockfile, try_lock};

/// How long a reader that is short of tokens waits between sweeps of the pool.
const SWEEP_INTERVAL: Duration = Duration::from_millis(20);

/// Blocking policy for a single acquisition, derived once from `-n` / `-w`.
#[derive(Clone, Copy)]
pub enum Blocking {
    /// Block indefinitely (the default).
    Forever,
    /// One non-blocking attempt, then give up (`-n`).
    Nonblock,
    /// Keep trying until this instant, then give up (`-w SECONDS`).
    Until(Instant),
}

impl Blocking {
    pub fn from_opts(nonblock: bool, timeout: Option<f64>) -> Self {
        if nonblock {
            Blocking::Nonblock
        } else if let Some(secs) = timeout {
            Blocking::Until(Instant::now() + Duration::from_secs_f64(secs.max(0.0)))
        } else {
            Blocking::Forever
        }
    }

    /// How long to sleep before the next poll; `None` to give up.
    fn pause(self) -> Option<Duration> {
        match self {
            Blocking::Nonblock => None,
            Blocking::Forever => Some(SWEEP_INTERVAL),
            Blocking::Until(deadline) => {
                let left = deadline.saturating_duration_since(Instant::now());
                (!left.is_zero()).then(|| left.min(SWEEP_INTERVAL))
            }
        }
    }
}

/// Take one lock under the blocking policy. `Ok(true)` = held, `Ok(false)` =
/// could not acquire under `-n`/`-w`, `Err` = an unexpected lock error.
fn lock(file: &File, shared: bool, blocking: Blocking) -> Result<bool> {
    match blocking {
        Blocking::Nonblock => try_lock(file, shared),
        Blocking::Forever => {
            blocking_lock(file, shared)?;
            Ok(true)
        }
        Blocking::Until(deadline) => {
            let now = Instant::now();
            if deadline <= now {
                // Deadline already passed — one last non-blocking attempt.
                try_lock(file, shared)
            } else {
                lock_with_timeout(file, shared, deadline - now)
            }
        }
    }
}

/// Like [`lock`], but for a *borrowed* (caller-owned) descriptor in descriptor
/// mode, where a failed `-w` must leave **nothing** held. The difference is the
/// `Until` path: [`lock`] backs the timeout with a helper thread blocking on a
/// `try_clone` of the fd, and on timeout it abandons that helper. For a fd we
/// *own* (wrap mode) that is safe — the clone's open file description dies with
/// us. For a caller's inherited fd it is not: the clone shares the caller's
/// OFD, so a late acquire by the abandoned helper would leak a lock onto the
/// caller's fd past our exit. Polling with non-blocking attempts keeps every
/// acquisition synchronous, so a timeout provably leaves the fd untouched.
fn lock_borrowed(file: &File, shared: bool, blocking: Blocking) -> Result<bool> {
    match blocking {
        // `Nonblock`/`Forever` never abandon a helper on a clone: the first is a
        // synchronous `try_lock`; the second blocks on this very fd and returns
        // only once held. Only `Until` needs the polling treatment.
        Blocking::Nonblock => try_lock(file, shared),
        Blocking::Forever => {
            blocking_lock(file, shared)?;
            Ok(true)
        }
        Blocking::Until(deadline) => loop {
            if try_lock(file, shared)? {
                return Ok(true);
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(false);
            }
            thread::sleep((deadline - now).min(Duration::from_millis(20)));
        },
    }
}

/// The locks held for the child's lifetime. Dropping this releases them (the
/// kernel would anyway, on death); the order within does not matter.
pub struct Held {
    // Held only for its `Drop`: closing these fds releases the tokens. Never
    // read, by design — the value's lifetime *is* the effect.
    #[allow(dead_code)]
    guards: Vec<File>,
    /// The slot indices held: empty for a full-pool writer, which holds none.
    pub slots: Vec<usize>,
}

/// Derive `<lockfile><suffix>` (a sibling path next to the lockfile).
fn sibling(lockfile: &Path, suffix: &str) -> PathBuf {
    let mut name = lockfile.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    lockfile.with_file_name(name)
}

fn open_slot(slots_dir: &Path, i: usize) -> Result<File> {
    let path = slots_dir.join(format!("{i:02}"));
    open_lockfile(&path).with_context(|| format!("opening slot {}", path.display()))
}

/// Acquire `K` of `N` tokens on `lockfile`, or return `Ok(None)` when `-n`/`-w`
/// cannot. `main_file` is the already-opened resource lockfile.
///
/// `K == N` is the writer/exclusive path; `K < N` is a reader.
pub fn acquire(
    lockfile: &Path,
    main_file: File,
    tokens: usize,
    slots: &Slots,
    blocking: Blocking,
    verbose: bool,
) -> Result<Option<Held>> {
    let pool = slots.pool();
    debug_assert!(tokens >= 1 && tokens <= pool);

    let intent = open_lockfile(&sibling(lockfile, ".intent")).context("opening intent gate")?;

    if tokens == pool {
        // Writer: hold the entry gate exclusive for wait+run (blocks new
        // readers at the gate), then take the resource lock exclusive (drains
        // current readers / legacy holders). No slots — the exclusive resource
        // lock already excludes every reader.
        if !lock(&intent, false, blocking)? {
            return Ok(None);
        }
        if verbose {
            eprintln!("flock: holding writer gate, waiting for the pool to drain…");
        }
        if !lock(&main_file, false, blocking)? {
            return Ok(None);
        }
        return Ok(Some(Held {
            guards: vec![intent, main_file],
            slots: Vec::new(),
        }));
    }

    // Reader: pass briefly through the exclusive entry gate (blocked only while
    // a writer holds it), take the resource lock shared (interop), release the
    // gate, then allocate K slots under the allocator mutex.
    if !lock(&intent, false, blocking)? {
        return Ok(None);
    }
    if !lock(&main_file, true, blocking)? {
        return Ok(None);
    }
    drop(intent); // entry gate is pass-through for readers

    let slots_dir = sibling(lockfile, ".slots");
    std::fs::create_dir_all(&slots_dir)
        .with_context(|| format!("creating slots dir {}", slots_dir.display()))?;
    // Open all N slot files up front, then let the shared allocator lock K of
    // them; the rest drop (and release) at the end of this call.
    let slot_files: Vec<File> = (0..pool)
        .map(|i| open_slot(&slots_dir, i))
        .collect::<Result<_>>()?;
    let refs: Vec<&File> = slot_files.iter().collect();
    // A returned `None` releases everything by dropping `slot_files`/`main_file`.
    let Some(indices) = take_slots(lockfile, &refs, &slots.groups, tokens, blocking, verbose)?
    else {
        return Ok(None);
    };
    drop(refs);

    let mut guards = Vec::with_capacity(indices.len() + 1);
    guards.push(main_file);
    // Keep only the slot files we actually locked; dropping the others releases
    // them. Order within `guards` does not matter — each is held for its Drop.
    for (i, f) in slot_files.into_iter().enumerate() {
        if indices.contains(&i) {
            guards.push(f);
        }
    }
    Ok(Some(Held {
        guards,
        slots: indices,
    }))
}

/// Releases the borrowed-fd locks (`main`, plus any slots) on drop — unless
/// `disarm`ed on the success path. Descriptor mode takes its load-bearing locks
/// on the *caller's* inherited fds, wrapped in `ManuallyDrop`, so nothing is
/// released implicitly on an early return. This guard makes cleanup uniform
/// across **every** non-success exit of [`acquire_fd`] — a refused `-n`/`-w`, a
/// `-w` timeout, and a genuine I/O `Err` propagated by `?` — each of which would
/// otherwise leak a residual main-shared (which blocks writers) and any swept
/// slots onto the caller's fds past our exit. Unlocking an fd we don't currently
/// hold is a harmless no-op, so the guard can cover every fd it *might* have
/// locked without tracking exactly which succeeded.
#[cfg(unix)]
struct BorrowedLockGuard {
    fds: Vec<i32>,
    armed: bool,
}

#[cfg(unix)]
impl BorrowedLockGuard {
    fn new(fds: Vec<i32>) -> Self {
        Self { fds, armed: true }
    }

    /// Extend coverage to more fds (the slot fds, once we may start locking them).
    fn cover(&mut self, fds: &[i32]) {
        self.fds.extend_from_slice(fds);
    }

    /// The success path calls this: the locks are meant to persist on the
    /// caller's fds, so drop must NOT release them.
    fn disarm(&mut self) {
        self.armed = false;
    }
}

#[cfg(unix)]
impl Drop for BorrowedLockGuard {
    fn drop(&mut self) {
        use std::mem::ManuallyDrop;
        use std::os::unix::io::FromRawFd as _;

        if !self.armed {
            return;
        }
        for &fd in &self.fds {
            // SAFETY: each fd is a caller-inherited descriptor; ManuallyDrop
            // keeps us from closing it — we only release any lock we hold on it.
            let f = ManuallyDrop::new(unsafe { File::from_raw_fd(fd) });
            let _ = f.unlock();
        }
    }
}

/// Descriptor-mode weighted acquire — the fd analogue of [`acquire`].
///
/// The caller (a shell) has already opened the pool's files as *inherited* fds
/// that outlive us: `main_fd` on the lockfile itself, and — for a reader —
/// `slot_fds` on the `N` slot files (`<lockfile>.slots/00`..) in slot order.
/// We take the load-bearing locks (the shared/exclusive main lock, plus `K`
/// slot locks) on those inherited fds; because `flock(2)` locks live on the
/// open file description, they persist after we exit, held by the caller's
/// still-open fds exactly like plain descriptor mode. The transient
/// coordination locks (`.intent`, `.alloc`) are taken on *our own* fds and
/// release when we exit — they are never meant to outlive acquisition.
///
/// Returns the slot indices we locked (so the caller can report/track them), or
/// `Ok(None)` under `-n`/`-w`. `slot_fds` must be empty for a writer (`K==N`)
/// and length `pool` for a reader.
#[cfg(unix)]
pub fn acquire_fd(
    lockfile: &Path,
    main_fd: i32,
    slot_fds: &[i32],
    tokens: usize,
    slots: &Slots,
    blocking: Blocking,
    verbose: bool,
) -> Result<Option<Vec<usize>>> {
    use std::mem::ManuallyDrop;
    use std::os::unix::io::FromRawFd as _;

    let pool = slots.pool();
    debug_assert!(tokens >= 1 && tokens <= pool);

    let intent = open_lockfile(&sibling(lockfile, ".intent")).context("opening intent gate")?;

    // SAFETY: `main_fd` is a descriptor the caller passed us. ManuallyDrop keeps
    // us from `close(2)`-ing the caller's fd; we only lock it. The lock lives on
    // the shared OFD, so it stays held after we exit.
    let main_file = ManuallyDrop::new(unsafe { File::from_raw_fd(main_fd) });

    if tokens == pool {
        // Writer: hold the entry gate exclusive while waiting (blocks new
        // readers at the gate so the pool drains and we are not starved), then
        // take the main lock exclusive on the inherited fd.
        if !lock(&intent, false, blocking)? {
            return Ok(None);
        }
        if verbose {
            eprintln!("flock: holding writer gate, waiting for the pool to drain…");
        }
        // The guard releases main on any early/error exit; disarmed only on
        // success. `main_file` is the caller's fd, so `lock_borrowed` polls the
        // `-w` timeout rather than abandoning a helper on a clone that shares
        // the caller's OFD.
        let mut guard = BorrowedLockGuard::new(vec![main_fd]);
        if !lock_borrowed(&main_file, false, blocking)? {
            return Ok(None);
        }
        // Release the entry gate at acquisition — unlike wrap mode, where the
        // writer holds it for the child's whole run. This weakens nothing: once
        // the main lock is held exclusive, any new reader blocks on the main
        // lock itself (it can only take main *shared*), so dropping the gate
        // does not let a reader slip in. The gate exists purely to win the race
        // for main against a reader *stream*; that race is over once we hold
        // main. (`intent` is our own fd and would release on exit regardless;
        // dropping it here makes the intent explicit.)
        drop(intent);
        guard.disarm();
        return Ok(Some(Vec::new()));
    }

    // Reader: brief pass through the exclusive entry gate, main shared (interop),
    // release the gate, then allocate K of the inherited slot fds. Descriptor
    // mode is *all-or-nothing*: the load-bearing locks sit on the caller's fds
    // (ManuallyDrop releases nothing on its own), so `BorrowedLockGuard` releases
    // them on every non-success exit below — refusal, `-w` timeout, or a genuine
    // I/O `Err` propagated by `?` — leaving a residual main-shared (which would
    // block writers) plus any swept slots only when we actually succeed.
    if !lock(&intent, false, blocking)? {
        return Ok(None);
    }
    // `main_file` is the caller's fd — poll (never abandon a helper on a clone
    // of it). A `false` return means main was never acquired: nothing held.
    if !lock_borrowed(&main_file, true, blocking)? {
        return Ok(None);
    }
    drop(intent);

    // Main-shared is now held on the caller's fd; arm the guard before any
    // fallible step so an `Err` from the `?`s below still releases it.
    let mut guard = BorrowedLockGuard::new(vec![main_fd]);

    // SAFETY: each `slot_fds` entry is an inherited descriptor on a slot file.
    // ManuallyDrop keeps us from closing the caller's fds; the K locks we take
    // ride the caller's OFDs past our exit.
    let slot_files: Vec<ManuallyDrop<File>> = slot_fds
        .iter()
        .map(|&fd| ManuallyDrop::new(unsafe { File::from_raw_fd(fd) }))
        .collect();
    // Extend guard coverage to the slots before we may lock any of them, so an
    // `Err` or `None` from `take_slots` releases the swept slots too.
    guard.cover(slot_fds);
    let refs: Vec<&File> = slot_files.iter().map(|f| &**f).collect();
    let Some(indices) = take_slots(lockfile, &refs, &slots.groups, tokens, blocking, verbose)?
    else {
        return Ok(None);
    };

    guard.disarm();
    Ok(Some(indices))
}

#[cfg(not(unix))]
pub fn acquire_fd(
    _lockfile: &Path,
    _main_fd: i32,
    _slot_fds: &[i32],
    _tokens: usize,
    _slots: &Slots,
    _blocking: Blocking,
    _verbose: bool,
) -> Result<Option<Vec<usize>>> {
    anyhow::bail!("descriptor lock mode is only supported on unix");
}

/// A reader's slots, `tokens` rounded up to whole `groups`: at the head of the
/// queue, or ahead of it out of what the head can spare ([`crate::backfill`]).
/// Returns the indices locked, with those locks held on the passed `File`s.
/// Shared by wrap ([`acquire`]) and descriptor ([`acquire_fd`]) mode: every slot
/// lock here is a non-blocking attempt, so it is safe on the caller's borrowed
/// fds as well as on owned ones. On a `None` return partial locks may stay held
/// on the passed `File`s; the caller releases them (wrap by dropping the owned
/// `File`s, descriptor by unlocking).
fn take_slots(
    lockfile: &Path,
    slots: &[&File],
    groups: &[Vec<usize>],
    tokens: usize,
    blocking: Blocking,
    verbose: bool,
) -> Result<Option<Vec<usize>>> {
    let alloc_path = sibling(lockfile, ".alloc");
    let alloc = open_lockfile(&alloc_path).context("opening allocator lock")?;
    let queue = open_lockfile(&alloc_path).context("opening allocator lock")?;
    let offers =
        open_lockfile(&sibling(lockfile, ".backfill")).context("opening backfill offer")?;
    let entry = enter(queue, blocking, || {
        take_offered(&offers, &alloc, slots, groups, tokens)
    })?;
    match entry {
        Entry::Head(_alloc) => allocate_indices(slots, groups, tokens, blocking, &offers),
        Entry::Ahead(indices) => {
            if verbose {
                eprintln!("flock: let in ahead of a larger request, which this cannot delay");
            }
            Ok(Some(indices))
        }
        Entry::Refused => Ok(None),
    }
}

/// How a reader got past the queue for the allocator.
enum Entry {
    /// It is the head: this is the allocator, locked.
    Head(File),
    /// It took these slots, which the head offered.
    Ahead(Vec<usize>),
    /// `-n`/`-w` ran out.
    Refused,
}

/// Queue for the allocator, trying `ahead` every [`SWEEP_INTERVAL`] meanwhile.
///
/// A helper thread blocks on the lock, which keeps this reader's place in the
/// kernel's queue as polling would not. One let in ahead leaves that thread in
/// line: its turn comes to nothing, since the lock is dropped as soon as it is
/// taken. `alloc` is our own open file, so it can outlive this call.
fn enter(
    alloc: File,
    blocking: Blocking,
    mut ahead: impl FnMut() -> Result<Option<Vec<usize>>>,
) -> Result<Entry> {
    if try_lock(&alloc, false)? {
        return Ok(Entry::Head(alloc));
    }
    if let Some(indices) = ahead()? {
        return Ok(Entry::Ahead(indices));
    }
    if matches!(blocking, Blocking::Nonblock) {
        return Ok(Entry::Refused);
    }
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("flock-queue".into())
        .spawn(move || {
            // Unreceived, the file is dropped, and the lock with it.
            let _ = tx.send(blocking_lock(&alloc, false).map(|()| alloc));
        })
        .context("spawning allocator wait thread")?;
    loop {
        let Some(pause) = blocking.pause() else {
            return Ok(Entry::Refused);
        };
        match rx.recv_timeout(pause) {
            Ok(locked) => return Ok(Entry::Head(locked?)),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => bail!("the allocator wait thread died"),
        }
        if let Some(indices) = ahead()? {
            return Ok(Entry::Ahead(indices));
        }
    }
}

/// Take `tokens` out of the slots the head of the queue offers, if it offers
/// enough of them in whole `groups`; all or nothing.
fn take_offered(
    offers: &File,
    alloc: &File,
    slots: &[&File],
    groups: &[Vec<usize>],
    tokens: usize,
) -> Result<Option<Vec<usize>>> {
    // Unlocked, so perhaps torn or out of date: only to stay out of the way
    // when there is nothing to take.
    if Offer::read(offers).is_none_or(|offer| offer.slots.len() < tokens) {
        return Ok(None);
    }
    if !try_lock(offers, false)? {
        return Ok(None);
    }
    let taken = take_offered_locked(offers, alloc, slots, groups, tokens);
    offers.unlock()?;
    taken
}

fn take_offered_locked(
    offers: &File,
    alloc: &File,
    slots: &[&File],
    groups: &[Vec<usize>],
    tokens: usize,
) -> Result<Option<Vec<usize>>> {
    let Some(offer) = Offer::read(offers) else {
        return Ok(None);
    };
    // Only the head's word counts, and only while it is the head.
    let head = backfill::owners(&[alloc]).and_then(|owners| owners[0]);
    if head != Some(offer.pid) {
        return Ok(None);
    }
    let mut taken: Vec<usize> = Vec::with_capacity(tokens);
    for group in groups {
        if taken.len() >= tokens {
            break;
        }
        if group.iter().all(|i| offer.slots.contains(i)) && try_lock_group(slots, group)? {
            taken.extend(group);
        }
    }
    if taken.len() < tokens {
        for &i in &taken {
            slots[i].unlock()?;
        }
        return Ok(None);
    }
    taken.sort_unstable();
    Ok(Some(taken))
}

/// Grab at least `tokens` distinct free slots out of `slots` (length `pool`) in
/// whole `groups` (which partition the pool), holding the allocator lock: a
/// group is taken only when every slot of it is free.
///
/// Greedy: sweep the whole pool for whatever is free, and if that isn't enough,
/// sleep [`SWEEP_INTERVAL`] and sweep again, until `tokens` are held or the
/// deadline passes. The caller holds the allocator lock throughout, so two
/// allocators can never deadlock each holding part of what the other needs, and
/// nobody takes a slot we were about to get but the ones we offer: those we can
/// do without are left unlocked between sweeps for smaller requests.
///
/// It polls because `flock(2)` cannot wait on "any one of these fds". Blocking
/// on one chosen slot instead waits for *that* slot's holder, however long it
/// runs, while slots elsewhere free up and go unused; and since the allocator
/// lock is held all that time, every other waiter stalls too.
fn allocate_indices(
    slots: &[&File],
    groups: &[Vec<usize>],
    tokens: usize,
    blocking: Blocking,
    offers: &File,
) -> Result<Option<Vec<usize>>> {
    let mut held: Vec<usize> = Vec::with_capacity(tokens);
    // The groups offered, and what was free when they were.
    let mut offered: Vec<Vec<usize>> = Vec::new();
    let mut offered_of: Vec<usize> = Vec::new();
    // The first sweep needs no lock on the offer: we have made none, and any
    // other's died with its head.
    let mut offers_locked = false;
    loop {
        for group in groups {
            if held.len() >= tokens {
                break;
            }
            if held.contains(&group[0]) {
                continue;
            }
            if try_lock_group(slots, group)? {
                held.extend(group);
            }
        }
        if held.len() >= tokens {
            held.sort_unstable();
            return Ok(Some(held));
        }
        if matches!(blocking, Blocking::Nonblock) {
            return Ok(None);
        }
        if !offers_locked {
            offers_locked = try_lock(offers, false)?;
        }
        // Somebody is reading the offer: hold on to everything until next time.
        if offers_locked {
            held.sort_unstable();
            if held != offered_of {
                offered = backfill::owners(slots)
                    .map(|owners| backfill::offer(groups, &held, tokens, &owners))
                    .unwrap_or_default();
                let offer = Offer {
                    pid: std::process::id().cast_signed(),
                    slots: offered.concat(),
                };
                // Unwritable (another user's file) only costs the backfilling.
                if offer.write(offers).is_err() {
                    offered.clear();
                }
                offered_of.clone_from(&held);
            }
            for &i in offered.iter().flatten() {
                slots[i].unlock()?;
            }
            held.retain(|i| !offered.iter().flatten().any(|o| o == i));
            offers.unlock()?;
        }
        // Everything we can lock is ours to sweep again only under the lock.
        loop {
            let Some(pause) = blocking.pause() else {
                return Ok(None);
            };
            thread::sleep(pause);
            offers_locked = try_lock(offers, false)?;
            if offers_locked {
                break;
            }
        }
    }
}

/// Lock every slot of `group`, or none: a slot already taken releases the ones
/// this call locked before it.
fn try_lock_group(slots: &[&File], group: &[usize]) -> Result<bool> {
    for (n, &i) in group.iter().enumerate() {
        if !try_lock(slots[i], false)? {
            for &taken in &group[..n] {
                slots[taken].unlock()?;
            }
            return Ok(false);
        }
    }
    Ok(true)
}

/// A pool's slots, in the groups a reader takes them in: each group whole or
/// not at all. The groups partition `0..pool`.
pub struct Slots {
    groups: Vec<Vec<usize>>,
}

impl Slots {
    /// One group per slot: plain weighted mode, and `--cpus` without `--cores`.
    pub fn single(pool: usize) -> Self {
        Slots {
            groups: (0..pool).map(|i| vec![i]).collect(),
        }
    }

    /// A physical core's slots per group (`--cores`; see `cpus::core_groups`).
    pub fn cores(groups: Vec<Vec<usize>>) -> Self {
        Slots { groups }
    }

    pub fn pool(&self) -> usize {
        self.groups.iter().map(Vec::len).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot_files(dir: &Path, n: usize) -> Vec<File> {
        (0..n).map(|i| open_slot(dir, i).unwrap()).collect()
    }

    fn offers(dir: &assert_fs::TempDir) -> File {
        open_lockfile(&dir.path().join("offers")).unwrap()
    }

    #[test]
    fn a_group_is_taken_whole_or_not_at_all() {
        let dir = assert_fs::TempDir::new().unwrap();
        let mine = slot_files(dir.path(), 4);
        let other = slot_files(dir.path(), 4);
        // Another holder has slot 1: the second slot of the first core.
        assert!(try_lock(&other[1], false).unwrap());
        let refs: Vec<&File> = mine.iter().collect();
        let cores = Slots::cores(vec![vec![0, 1], vec![2, 3]]);

        let got =
            allocate_indices(&refs, &cores.groups, 2, Blocking::Nonblock, &offers(&dir)).unwrap();
        assert_eq!(got, Some(vec![2, 3]), "the half-held core is skipped");
        assert!(
            try_lock(&other[0], false).unwrap(),
            "slot 0, locked while trying the half-held core, was released"
        );
    }

    #[test]
    fn tokens_round_up_to_whole_groups() {
        let dir = assert_fs::TempDir::new().unwrap();
        let mine = slot_files(dir.path(), 4);
        let refs: Vec<&File> = mine.iter().collect();
        let cores = Slots::cores(vec![vec![0, 2], vec![1, 3]]);
        let got =
            allocate_indices(&refs, &cores.groups, 3, Blocking::Nonblock, &offers(&dir)).unwrap();
        assert_eq!(got, Some(vec![0, 1, 2, 3]));
        assert_eq!(cores.pool(), 4);
    }

    #[test]
    fn a_refused_request_reports_none() {
        let dir = assert_fs::TempDir::new().unwrap();
        let mine = slot_files(dir.path(), 2);
        let other = slot_files(dir.path(), 2);
        assert!(try_lock(&other[0], false).unwrap());
        let refs: Vec<&File> = mine.iter().collect();
        let cores = Slots::cores(vec![vec![0, 1]]);
        let got =
            allocate_indices(&refs, &cores.groups, 1, Blocking::Nonblock, &offers(&dir)).unwrap();
        assert_eq!(got, None);
    }
}
