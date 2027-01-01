# flock

`flock` runs a command while holding an atomic, OS-managed, death-safe file
lock. It is a small, portable subset of util-linux / discoteq
[`flock(1)`](https://man7.org/linux/man-pages/man1/flock.1.html), suitable as a
drop-in machine-wide mutex for scripts and test harnesses.

The lock is a real kernel advisory lock (`flock(2)` on unix, `LockFileEx` on
Windows). Two properties are the whole point:

- **Atomic, no TOCTOU.** Acquisition is arbitrated by the kernel on the open
  file description. There is no observe-then-act window, so two processes can
  never both believe they hold the lock.
- **Death-safe.** The lock lives on the open file descriptor, not on the file's
  existence. The kernel releases it the instant the holding fd closes —
  including when the process is `SIGKILL`ed. There is no stale lock file to
  garbage-collect, and `flock` never unlinks the lockfile.

The CLI API follows https://github.com/discoteq/flock , this is just a little
easier to install.

> [!NOTE]
> Entirely vibe coded, use it if you'd like :shrug::robot:

## Usage

`flock` has two forms, mirroring util-linux `flock(1)`.

### Wrap mode — lock around a command

```
flock [OPTIONS] <lockfile> <command> [args...]
```

`flock` opens (creating if absent) `<lockfile>`, acquires an exclusive advisory
lock on it, runs `<command>` as a child while the lock is held, then releases
the lock when the child exits and propagates the child's exit status.

```bash
# Serialize a critical section across processes/machines:
flock /tmp/build.lock ./run-tests.sh

# Fail immediately instead of waiting if the lock is held:
flock -n /tmp/build.lock ./run-tests.sh

# Wait up to 30 seconds, then give up:
flock -w 30 /tmp/build.lock ./run-tests.sh
```

### Descriptor mode — lock an already-open fd

```
flock [OPTIONS] <fd>          # lock the inherited descriptor, then exit
flock -u <fd>                 # release it
```

When the target is a bare integer and no command follows, `flock` takes the
lock on that **already-open file descriptor** and exits immediately, leaving the
lock held. This is the `exec 9>>lockfile; flock 9` shell idiom: the lock
persists past `flock`'s exit because your shell's fd `9` still refers to the
same open file description, and `flock(2)` only releases once every fd to that
description is closed — i.e. when the shell exits or is `SIGKILL`ed. It's the
drop-in replacement for hand-rolled `fcntl.flock`-on-fd helpers.

```bash
exec 9>>/tmp/build.lock   # open fd 9 on the lockfile
flock -n 9 || exit 1      # take the lock (or bail if held); lock stays held
# ... critical section; the lock is released automatically when this shell
#     exits, even on SIGKILL ...
flock -u 9                # optional: release explicitly while still running
```

Descriptor mode is unix-only (it relies on fd inheritance and `flock(2)`).

### Weighted mode — a token pool instead of a plain lock

```
flock --tokens K --pool N <lockfile> <command> [args...]
```

Instead of one exclusive lock, `--tokens K --pool N` treats the lockfile as a
counting semaphore of `N` tokens and takes `K` of them for the child's
lifetime. This serializes a shared resource by *weight* rather than by "one
command at a time":

- `K < N` is a **shared reader** — several run concurrently as long as their
  tokens sum to at most `N`.
- `K == N` is a **writer** — it drains the whole pool, so it is exclusive.
- A reader that would push the pool past `N` waits (or, with `-n`/`-w`, fails)
  until enough tokens free up.

```bash
# 16-token pool: a unit suite takes ~5, a big run takes all 16.
flock --tokens 5  --pool 16 /tmp/box.lock ./unit-tests.sh    # shared
flock --tokens 16 --pool 16 /tmp/box.lock ./full-e2e.sh      # exclusive
```

**No writer starvation.** A full-pool writer publishes intent on an entry gate
and holds it for the duration; new readers block at the gate, so the pool
drains and the writer acquires within one drain rather than being starved by a
continuous reader stream.

**Death-safety is unchanged.** Every token is an open fd with a kernel lock, so
a `SIGKILL`ed holder frees all of its tokens immediately — no stale slot files
to garbage-collect.

**Interoperates with plain exclusive holders, for correctness only.** Weighted
mode keeps the main lockfile itself in the protocol: readers hold it *shared*,
a full-pool writer holds it *exclusive*. So a process taking a plain
`flock <lockfile>` exclusive lock (e.g. an older binary that predates
`--tokens`) blocks every token holder, and any token holder blocks it. Old and
new callers stay mutually exclusive on the same lockfile — but all callers that
*do* use weighted mode must pass the **same `--pool`**, since the pool size
defines the slot set.

What a plain exclusive holder does **not** get is the writer preference above.
It never takes the entry gate, and `flock(2)` itself prefers nobody, so while it
waits for the lockfile every new weighted reader passes the open gate and takes
the lockfile shared ahead of it: a steady stream of readers starves it
indefinitely. And once it holds the lockfile it has excluded the whole pool
whatever its own load, so every weighted waiter pays for its full run; a
full-pool weighted writer waiting behind it holds the gate meanwhile, which
stalls every reader too. Two repositories sharing one lockfile saw both
directions at once, with waits of over an hour each way. A participant that
wants fairness as well as exclusion takes tokens through this mode — in wrap
mode, or in descriptor mode from a language without a `flock` binding (open the
lockfile and the slot files, run `flock --lock-fd ... --slot-fds ...`, keep the
descriptors open) — and never a bare `LOCK_EX` on the lockfile.

Derived paths: weighted mode creates siblings of the lockfile —
`<lockfile>.intent` (the writer-preference entry gate), `<lockfile>.alloc` (an
internal slot-allocator mutex), `<lockfile>.backfill` (the slots a waiting reader
can spare), and `<lockfile>.slots/NN` (the `N` slot
files). Like the lockfile, they are created on demand and never unlinked.

A reader that finds too few free slots holds what it found and re-checks the
whole pool every 20 ms, taking slots as any holder releases them. It keeps the
allocator mutex while it waits, so it is the head of the queue and the readers
behind it wait their turn, except for those that cannot delay it.

**Small requests run ahead when they cannot delay the head (Linux).** With a
pool of 30, a holder of 24 and a request for 22 waiting, the 6 free slots are no
use to that request: once the 24 end, it has 30 to choose from. So the head
leaves them unlocked, and a request for up to 6 runs there at once. `flock`
knows nobody's run time, so the head spares only the slots it can do without
*whichever* holders finish first, in whatever order. When there are none (a pool
of 30, holders of 20 and 4, a request for 26: it needs all 6 free slots when the
20 end), everybody waits behind it.

This is the backfilling of batch schedulers (EASY), with that rule in place of
their declared run times. The guarantee is the head's alone: a request further
back can be overtaken until it reaches the head, and is then never delayed
again. A waiting full-pool writer needs every slot, so nobody passes it. The
offer is made through `<lockfile>.backfill` and slots are attributed to holders
through `/proc/locks`; where that shows nothing, and with an older `flock` at
the head, the queue is served strictly in turn.

A stuck holder is therefore a stall for the whole pool. A holder that
stops making progress while it holds tokens (waiting on something outside the
pool that never arrives) keeps them indefinitely; the next reader that needs
some of them holds the allocator while it waits, and the readers behind it that
it cannot let past wait too. Nothing in the pool can time such a
holder out, because nothing in the pool can tell a stalled holder from a slow
one. Name it with [`flock --status`](#pool-status---status-linux), then fix or
stop it at its source.

On Windows the locks are `LockFileEx`-based like the rest of the tool; the
concurrency proofs in the test suite are exercised on unix.

#### Weighted mode on an inherited descriptor

Weighted mode works in descriptor mode too, so a shell can hold tokens on
inherited fds — the same way `exec 9>lock; flock 9` holds a plain lock — and a
pool can mix wrap-mode and descriptor-mode participants freely (they coordinate
through the same `<lockfile>` and its siblings).

A **full-pool writer** (`--tokens N --pool N`) needs only the main fd, because
draining the pool *is* taking the main lock exclusive:

```bash
exec 9<>/tmp/box.lock
flock --tokens 16 --pool 16 --lock-fd 9 /tmp/box.lock || exit 1
# ... exclusive critical section; released when this shell exits or:
flock -u 9
```

A **weighted reader** (`--tokens K` with `K < N`) needs `K` counted tokens, and
each token is a lock on a distinct slot file that must outlive `flock`. Since a
helper process cannot hand descriptors back to its parent, *the caller* pre-opens
all `N` slot files as inherited fds; `flock` locks `K` free ones (the locks ride
your fds past its exit) and prints the fd numbers it took:

```bash
lock=/tmp/box.lock
exec 9<>"$lock"                 # fd 9: the main lock
mkdir -p "$lock.slots"
for i in $(seq 0 15); do        # fds 10..25: the 16 slot files, in order
  printf -v slot '%02d' "$i"    # (bash; POSIX sh: slot=$(printf '%02d' "$i"))
  eval "exec $((10 + i))<>\"$lock.slots/$slot\""
done

# Take 5 of 16 tokens. Prints the slot fds it locked, e.g. "10 11 12 13 14".
flock --tokens 5 --pool 16 --lock-fd 9 --slot-fds 10-25 "$lock" || exit 1

# ... shared critical section ...

# Release by closing the fds (shell exit / SIGKILL) or explicitly per fd:
for fd in 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25; do flock -u "$fd"; done
```

`--slot-fds` takes an inclusive range (`10-25`) or a comma list (`10,11,12`),
listing exactly `--pool` descriptors in slot order (fd for slot `00`, slot `01`,
…). Leaving the unused slot fds open is harmless — only a *locked* slot counts
against the pool.

`flock` itself takes any fd number, but *your shell* may not: POSIX only
requires redirections on fds 0-9, and strict shells hold to it — under dash
(`/bin/sh` on Debian and Ubuntu) `exec 10<>f` is an error, since `10` parses as
a command name. The example above is `#!/bin/bash`; for a pool that must run
under `/bin/sh`, keep every fd single-digit (up to 7 slots alongside the main
fd) or re-exec under bash.

**Acquisition is all-or-nothing.** On a refused `-n`/`-w`, `flock` releases
every lock it took while trying — including the main-shared lock and any slot it
had already swept — so a failed attempt leaves *none* of your descriptors
locked. You never have to unwind a partial acquisition yourself; closing the fds
on failure remains fine hygiene but is not required for correctness.

**Descriptor/wrap equivalence.**

It's possible to do everything with either the inhereted FD or wrap a command mode.
The only asymmetry is the extra plumbing the fd form needs, and it
is there for a verified reason:

| Feature | Descriptor mode | Basis |
|---|---|---|
| `-s` / `-x` / `-n` / `-w` / `-u` | ✅ | Same `flock(2)` call on the inherited fd. |
| Weighted full pool (`K == N`) | `--lock-fd` | The inherited main fd carries the exclusive lock; the writer-preference gate is held only while waiting. |
| Weighted reader (`K < N`) | `--lock-fd` + `--slot-fds` (caller pre-opens `N` slot fds) | `K` tokens need `K` descriptors that outlive `flock`; a helper can't install fds into its parent, so the caller opens them. |


#### A token is a CPU: `--cpus` (Linux)

Tokens on their own only *count* a holder's weight: nothing stops a holder
from running more threads than it took tokens for. A test runner that sizes
itself to the machine (a worker per CPU) then spills onto every other
holder's share, and the pool happily admits several of them side by side.

With `--cpus` (and `--pool` set to the machine's CPU count), slot `i` is the
machine's `i`-th online CPU, and a reader is confined to the CPUs of the
slots it holds. Holders run on disjoint CPUs, and a runner that sizes itself
from the CPUs it may use (Rust's `available_parallelism`, Node's
`os.availableParallelism`, `nproc`) sizes itself to its tokens.

```bash
flock --cpus --tokens 8 --pool "$(nproc --all)" /tmp/box.lock cargo nextest run
```

Wrap mode runs the command confined. Descriptor mode can't confine its
caller, so it prints the CPUs on a second stdout line, as a cpulist
`taskset -c` takes, after the held slot fds. The caller confines itself, for
example with `os.sched_setaffinity` or `taskset -c`. A full-pool writer is
not confined: it has the whole box. If confinement fails (a cpuset that
excludes those CPUs), wrap mode runs the command unconfined and says so.
The tokens are still held.

#### Whole physical cores: `--cores` (Linux)

On a machine with SMT (hyperthreading), two CPUs can be two threads of one
physical core, sharing its execution units and caches. `--cpus` alone keeps
holders on disjoint CPUs, but not on disjoint *cores*: a reader can get one
thread of a core while another holder runs on its sibling, and each gets
roughly half a core when both are busy. That is invisible to a CPU count and
slows a run with wall-clock expectations (a browser test suite) for no
reason it can see.

With `--cores` (it needs `--cpus`), a reader takes its slots in whole cores:
every slot whose CPU shares a core with one it holds, read from each CPU's
`topology/thread_siblings_list`. `--tokens` is rounded up to whole cores (3
tokens on a two-thread-per-core machine hold 4 CPUs), and a core with any
thread held by another reader is skipped. So no other `--cpus` holder, `--cores` or
not, ever runs on a sibling of a `--cores` reader's CPUs. A CPU whose
topology cannot be read counts as a core of its own, so without SMT this is
plain `--cpus`. Give it with `--pool` equal to the machine's CPU count, as
`--cpus` asks: a CPU whose sibling has no slot in a smaller pool is a core
of one slot, so an unpooled process may still run on that sibling. A
reader may hold more slots than its `--tokens`, and `--status` shows the
slots held.

```bash
flock --cpus --cores --tokens 8 --pool "$(nproc --all)" /tmp/box.lock pnpm playwright test
```

Every participant passing `--cores` also packs the box better: readers
without it take the lowest free slots, which on a machine that numbers one
thread of every core before the second threads (CPU `i` and `i + cores`)
leaves half-used cores that a `--cores` reader must wait past. A `--cores`
reader waiting for whole cores holds the allocator like any waiting reader,
and lets others past only in whole cores, and only while no core is split
between two holders.

#### Tokens a run did not need (Linux)

In wrap mode with `--cpus`, `flock` samples the CPUs the command keeps busy
once a second, and when it exits says so on stderr if it needed far fewer than
it held:

```text
flock: warning: E2E held 14 CPUs for 130s but needed about 4.4 (95th percentile; mean 1.6): --tokens 5 would have been enough
```

It warns when the 95th percentile of the samples is under half the CPUs held,
at least 4 of them were to spare, and they were held for 30 seconds or more
(`--usage-warning-after`). A second in which the held CPUs were at least 90%
busy, whoever kept them so, counts as needing all of them, so a run crowded out
by processes outside the pool is not blamed for it. The warning changes neither
the locking nor the exit code. `--no-usage-warning` turns it off, for a weight
that stands for something else, such as memory. A full-pool writer is never
judged.

#### A run that kept stalling (Linux)

The same samples show a run that had too few CPUs. The kernel counts how long
each thread was ready to run and had no CPU to run on. `flock` warns when, in at
least half the samples, the run's threads spent longer waiting like that than
running, and the message depends on who had the CPUs meanwhile:

```text
flock: warning: E2E kept stalling: in 71 of 90 samples its threads waited for a CPU longer than they ran; it had work for about 31.0 CPUs and held 12: give it more --tokens, or fewer workers
flock: warning: E2E kept stalling: in 71 of 90 samples its threads waited for a CPU longer than they ran; processes outside its tokens used about 5.1 of the 12 CPUs it held
```

The second is not a weight to change: something runs on the machine without
taking tokens. A third form, for CPUs that were less than 90% busy, points at a cgroup
CPU quota or an affinity narrower than the tokens. A run that merely fills its
CPUs is well weighed and hears nothing. Threads that live for less than a second
or so are partly missed, so a run made of very short processes can stall
unnoticed. `--usage-warning-after` and `--no-usage-warning` apply here too, and a
run that stalled is never also told that it held too much.

#### Both warnings in descriptor mode: `--watch` (Linux)

In descriptor mode `flock` has exited before the work starts, so the holder
starts a watcher itself, with the CPUs `--cpus` printed and its own pid:

```bash
exec {watch}> >(exec flock --watch "$cpus" --label E2E $$)
make test {watch}>&- & job=$!   # the work, without the watcher's pipe
wait "$job"                     # not a bare `wait`
exec {watch}>&-                 # release: the watcher gives its verdict and exits
```

A bare `wait` in bash can wait for the watcher too, which is waiting for you: name
the jobs. And a child that inherits the pipe and outlives the release puts the
verdict off until it or the holder ends, so close the pipe for it as above.

The watcher stops when its stdin ends or the holder exits, so it needs a pipe
(with `</dev/null` it stops at once). It closes every lock descriptor it
inherits, so it cannot keep the tokens held. It counts the holder's process tree
and every process confined to those CPUs. It exits `0` whatever its
verdict, and `125` if it can't watch: the holder is gone, or the kernel is older
than 5.9. A full-pool writer gets no CPUs from `--cpus`, so start no watcher for
it.

### Options

| Flag | Description |
|------|-------------|
| `-n`, `--nonblock` | Fail immediately (exit with the conflict code) if the lock is held, instead of waiting. |
| `-w`, `--timeout <SECONDS>` | Wait at most `SECONDS` (fractional allowed) for the lock, then fail with the conflict code. |
| `-s`, `--shared` | Take a shared lock instead of an exclusive one. |
| `-x`, `--exclusive` | Take an exclusive lock (the default; accepted for `flock(1)` parity). |
| `--tokens <K>` | Weighted mode: take `K` tokens from the `--pool`. `K == N` is exclusive. Requires `--pool`. Works in wrap mode (`<lockfile> <command>`) and descriptor mode (with `--lock-fd`). |
| `--pool <N>` | Weighted-mode pool size. All callers sharing a lockfile must pass the same value. Requires `--tokens`. |
| `--lock-fd <FD>` | Descriptor-mode weighted acquire: the caller's inherited fd on the lockfile itself. Requires `--tokens`. |
| `--slot-fds <SPEC>` | Descriptor-mode weighted reader (`K < N`): the caller's inherited fds on the `N` slot files, in slot order — an inclusive range `FIRST-LAST` or a comma list. Requires `--lock-fd`. |
| `--cpus` | Weighted mode, Linux: confine a reader to the CPUs of its slots (slot `i` is the `i`-th online CPU); descriptor mode prints them on a second stdout line instead. Requires `--tokens`. |
| `--cores` | With `--cpus`: a reader takes whole physical cores, every slot whose CPU shares a core with one it holds; `--tokens` rounds up to whole cores. Requires `--cpus`. |
| `--no-usage-warning` | With `--cpus`, wrap mode: don't warn when the command needed far fewer CPUs than it held, or kept waiting for more. |
| `--usage-warning-after <SECONDS>` | With `--cpus` in wrap mode, or `--watch`: warn only when the tokens were held at least this long (default `30`). |
| `--watch <CPUS>` | Linux: warn about the weight of a descriptor-mode holder, whose pid is the target, instead of locking anything (see above). Takes no command. |
| `-E`, `--conflict-exit-code <N>` | Exit code to use when `-n`/`-w` cannot acquire the lock (default `1`, matching util-linux). |
| `-u`, `--unlock` | Descriptor mode only: release the lock held on `<fd>` (`flock -u <fd>`). |
| `--label <TEXT>` | Record a human-readable label in the holder sidecar so a waiter can report who holds the lock (wrap mode). |
| `--event-log <PATH>` | Append a JSON line per step of the acquisition (env `FLOCK_EVENT_LOG`; see below). |
| `-v`, `--verbose` | Log lock waiting/acquisition to stderr. |
| `--status` | Linux: report the token pool on `<lockfile>` instead of locking anything (see below). Takes no command. |
| `--json` | With `--status`: print JSON instead of text. |
| `--idle-after <SECONDS>` | With `--status`: a holder up at least this long whose processes use no CPU over the sample is flagged idle (default `900`). |
| `--sample <SECONDS>` | With `--status`: how long to watch holders' CPU use (default `2`); `0` skips the sample and the idle check. |

### Exit codes

- The **child's exit code** on success (a signalled child yields `128 + signum`
  on unix).
- The **conflict exit code** (default `1`, override with `-E`) when `-n`/`-w`
  cannot acquire the lock.
- `127` if the command cannot be found, `126` if it cannot be executed, `125`
  if `flock` itself fails.
- `--status` exits `0`, or `3` when it flags a holder idle.

### Holder diagnostics

In wrap mode, while the lock is held `flock` writes a best-effort
`<lockfile>.holder` sidecar containing the holder's pid, `--label`, start time,
and lock mode (descriptor mode has no path to write it and skips it). A
waiter run with `-v` reports "held by …" from it. The sidecar is purely
diagnostic — it is never consulted for mutual exclusion, so a stale sidecar
left by a `SIGKILL`ed holder is harmless and is overwritten by the next holder.

### Pool status: `--status` (Linux)

```sh
flock --status /tmp/ci.lock
```

```text
pool /tmp/ci.lock: 64 slots, 64 held, 0 free

holding:
  pid 1460518  44 tokens  up 6h04m  cpu 0.0% over 2.0s  IDLE: up over 15m00s and its processes are using no CPU
      cwd /home/me/src/app
      cmd python3 tools/run_tests.py nextest

allocating (the head of the queue: those waiting on .alloc run before it only in slots it can spare):
  pid 1712312  has 20 of 44 tokens  (flock pid 2108276)
      cwd /home/me/src/app-2
      cmd python3 tools/run_tests.py nextest

waiting:
  pid 2258090  on .alloc  wants 15
      under pid 990996: python3 tools/mutants.py
```

`--status` reads `/proc` and never opens the pool's files or takes a lock, so it
answers while the pool is wedged. It reports:

- **holding** — each process holding tokens, or the whole pool (a full-pool
  writer, or a plain exclusive `flock` on the lockfile). The holder is the
  process that owns the locked descriptors, found through
  `/proc/<pid>/fdinfo`: in descriptor mode that is the caller (the `flock` that
  took the locks has exited), and a caller and the processes sharing its
  descriptors count once, as their highest member. Its age, its CPU use over
  `--sample` seconds, its cwd and its command line. Its CPU use is that of its
  process tree and of every process confined to its slots' CPUs, so a detached
  process holding a `--cpus` run's tokens is credited with that run's work.
- **allocating** — the reader holding the allocator: the tokens it has and the
  tokens it wants.
- **waiting** — each process blocked on one of the pool's locks, with what it
  wants and its parent.
- the `<lockfile>.holder` sidecar, as a hint.

A holder up at least `--idle-after` seconds (default 900) whose processes
used under 2% of one CPU over the sample is flagged `IDLE`, and `--status`
exits `3`, so a script waiting on the pool can name the stall instead of
waiting on it. The process's age stands in for how long it has held its
tokens, which `/proc` does not record. `--json` prints the same report as JSON.

### Event log: `--event-log`

```sh
export FLOCK_EVENT_LOG=~/.local/state/flock/events.jsonl   # or --event-log PATH
```

`flock` appends one JSON line per step of every acquisition, to measure waits
over time and across versions:

| `event` | When | Its own fields |
| --- | --- | --- |
| `requested` | before the first attempt at the lock | |
| `acquired` | the lock is held | `waited_ms`, `held` (tokens, rounded up by `--cores`) |
| `refused` | `-n`/`-w` gave up | `waited_ms` |
| `released` | wrap mode: the command ended and the lock was let go | `waited_ms`, `held_ms`, `held`, `exit_code` |

Every line also has `v`, `ts_ms`, `flock_version`, `id` (shared by the lines of
one acquisition), `pid`, `ppid`, `cwd`, `mode` (`wrap` or `fd`), `lockfile`,
`label`, `shared`, `tokens` and `pool`.

An acquisition may lack its last line: descriptor mode exits with the lock held
and never sees the release, `flock -u` logs nothing, and a `flock` killed by a
signal writes nothing more. `--status` says who holds the pool now.

The log is advisory. Its directory must exist; a log that cannot be written is
reported on stderr and changes neither the lock nor the exit code. `flock` never
rotates it, but opens it anew for each line, so it can be renamed away.

### Installation

#### Install prebuilt binaries via shell script

```bash
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/quodlibetor/flock/releases/latest/download/flock-installer.sh | sh
```

#### Install prebuilt binaries via powershell script

```powershell
powershell -ExecutionPolicy ByPass -c "irm https://github.com/quodlibetor/flock/releases/latest/download/flock-installer.ps1 | iex"
```

#### Install prebuilt binaries via Homebrew

```bash
brew install quodlibetor/tap/flock
```

#### Install via mise

`flock`'s releases (built by `dist`) ship platform archives on GitHub Releases,
so mise can install them with its `github:` (ubi) backend:

```bash
mise use -g github:quodlibetor/flock
```

## Copying

All code is available under the MIT or Apache 2.0 license, at your option.

## Development

### Running tests

```bash
mise run test        # full suite (unit + integration)
mise run test-unit   # unit tests only
mise run test-int    # integration tests only
mise run test-linux  # full suite on Linux, in Docker (see Dockerfile.test)
```

The integration suite spawns real `flock` child processes to prove the
mutual-exclusion and death-release properties end-to-end.

#### The tests are not portable for free

They drive real shells and real process groups, and both of those differ
between a developer mac and CI. A green run on macOS says nothing about Linux,
which is what `mise run test-linux` is for — run it before pushing anything
that touches the harness. Two differences have already cost a red CI:

- **`/bin/sh` is dash on Debian and Ubuntu, bash on macOS.** POSIX only requires
  redirections on fds 0-9, and dash holds to it: `exec 10<>f` is an error there,
  because `10` parses as a command name. Harness scripts that open descriptors
  must stay single-digit — see `SLOT_FD0` in `tests/fd_weighted.rs`.
- **`kill(1)` is not one program.** BSD `kill` (macOS) treats `-KILL -<pgid>` as
  a process group; procps-ng `kill` (Debian/Ubuntu) exits 1 and leaves the group
  running, so holders outlive their kill and tests stall for the holder's whole
  `sleep`. Signal process groups with `libc::killpg` — a dev-dependency for
  exactly this — never by shelling out. Reap once, too: after a `Child` is
  waited on, its pid can be reused, so a second `killpg` on that number can hit
  an unrelated group.

### Performing a release

Ensure git-cliff and cargo-release are both installed (run `mise install` to
get them) and run `cargo release [patch|minor]`.

If things look good, run again with `--execute`. Pushing the resulting `vX.Y.Z`
tag triggers the `dist` release workflow, which builds the per-platform
binaries and installers and publishes them to a GitHub Release.
