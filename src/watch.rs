//! `--watch`: the weight check for a holder in descriptor mode.
//!
//! `flock` has exited by the time such a holder does its work, so the holder
//! starts this next to it. It watches until its stdin ends or the holder exits.
//! A holder that keeps the write end of a pipe to itself therefore can't leave a
//! watcher behind: closing the pipe asks for the verdict, and dying does too.

use std::io::{self, Read as _};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};

use crate::cpus;
use crate::usage::Monitor;

pub struct Options {
    pub pid: i32,
    pub cpus: Vec<usize>,
    pub label: Option<String>,
    pub warn_after: Duration,
    pub cpu_times: Option<PathBuf>,
}

pub fn run(opts: Options) -> Result<()> {
    close_inherited()?;
    let holder = pidfd(opts.pid).with_context(|| format!("watching process {}", opts.pid))?;
    let monitor = Monitor::start(opts.pid, opts.cpus, &cpus::online()?, opts.cpu_times)
        .context("starting the sampler")?;
    wait_for_end(&holder).context("waiting for the holder")?;
    if let Some(warning) = monitor.finish(opts.warn_after, opts.label.as_deref()) {
        eprintln!("{warning}");
    }
    Ok(())
}

/// Close every descriptor but stdin, stdout and stderr.
///
/// A lock lasts until the last descriptor on it is closed, and a shell hands
/// its own to whatever it starts. Keeping one would hold the tokens past the
/// holder's own end.
fn close_inherited() -> Result<()> {
    // SAFETY: called before this process has opened any descriptor of its own,
    // so no live File or OwnedFd is behind the ones it closes.
    let rc = unsafe { libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, 0u32) };
    if rc != 0 {
        return Err(io::Error::last_os_error())
            .context("closing inherited descriptors, which may hold the tokens");
    }
    Ok(())
}

/// A descriptor that polls readable once `pid` has exited, reaped or not.
fn pidfd(pid: i32) -> io::Result<OwnedFd> {
    // SAFETY: takes no pointers; a non-negative result is a new descriptor that
    // nothing else owns.
    unsafe {
        let fd = libc::syscall(libc::SYS_pidfd_open, pid, 0u32);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(OwnedFd::from_raw_fd(fd as i32))
    }
}

/// Return at the end of stdin or of the holder, whichever is first. What
/// arrives on stdin is discarded.
fn wait_for_end(holder: &OwnedFd) -> io::Result<()> {
    let mut stdin = io::stdin().lock();
    loop {
        let on = |fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let mut fds = [on(stdin.as_raw_fd()), on(holder.as_raw_fd())];
        // SAFETY: `fds` is a writable array of exactly the length passed.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        let [stdin_ready, holder_ended] = fds.map(|fd| fd.revents != 0);
        if holder_ended || (stdin_ready && stdin.read(&mut [0; 4096])? == 0) {
            return Ok(());
        }
    }
}
