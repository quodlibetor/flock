//! `/proc/locks`: which process took each `flock(2)` lock, and who waits.

use std::fs::Metadata;
use std::os::unix::fs::MetadataExt as _;

/// A file as `/proc/locks` names it: device major, minor, and inode.
pub type FileKey = (u32, u32, u64);

pub fn file_key(meta: &Metadata) -> FileKey {
    let dev = meta.dev();
    (libc::major(dev), libc::minor(dev), meta.ino())
}

/// One parsed `/proc/locks` (or fdinfo `lock:`) line.
#[derive(Debug, PartialEq, Eq)]
pub struct LockLine {
    /// A `->` line: this pid is waiting for the lock, not holding it.
    pub blocked: bool,
    /// `flock(2)` rather than a POSIX/OFD record lock.
    pub flock: bool,
    pub write: bool,
    /// The pid that took (or is waiting for) the lock.
    pub pid: i32,
    pub file: FileKey,
}

/// Parse a lock line: `N: [-> ]FLOCK  ADVISORY  WRITE <pid> <maj>:<min>:<ino> <start> <end>`,
/// with any `lock:` prefix fdinfo puts on it. The device numbers are hex.
pub fn parse_line(line: &str) -> Option<LockLine> {
    let line = line.strip_prefix("lock:").unwrap_or(line);
    let mut words = line.split_whitespace();
    words.next()?; // "N:"
    let mut kind = words.next()?;
    let blocked = kind == "->";
    if blocked {
        kind = words.next()?;
    }
    words.next()?; // ADVISORY / MANDATORY
    let write = match words.next()? {
        "WRITE" => true,
        "READ" => false,
        _ => return None,
    };
    let pid = words.next()?.parse().ok()?;
    let mut dev = words.next()?.split(':');
    let major = u32::from_str_radix(dev.next()?, 16).ok()?;
    let minor = u32::from_str_radix(dev.next()?, 16).ok()?;
    let ino = dev.next()?.parse().ok()?;
    Some(LockLine {
        blocked,
        flock: kind == "FLOCK",
        write,
        pid,
        file: (major, minor, ino),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_held_lock_with_hex_device_numbers() {
        assert_eq!(
            parse_line("12: FLOCK  ADVISORY  WRITE 1054921 103:01:2684619905 0 EOF"),
            Some(LockLine {
                blocked: false,
                flock: true,
                write: true,
                pid: 1054921,
                file: (0x103, 0x01, 2684619905),
            })
        );
    }

    #[test]
    fn parses_a_waiter_and_an_fdinfo_line() {
        let waiter =
            parse_line("79: -> FLOCK  ADVISORY  READ 2258090 00:2f:58077819 0 EOF").unwrap();
        assert!(waiter.blocked && !waiter.write);
        assert_eq!(waiter.file, (0, 0x2f, 58077819));
        let fdinfo = parse_line("lock:\t1: FLOCK  ADVISORY  READ 7 00:2f:5 0 EOF").unwrap();
        assert_eq!((fdinfo.pid, fdinfo.blocked), (7, false));
    }

    #[test]
    fn posix_locks_are_not_flock() {
        let posix =
            parse_line("1: POSIX  ADVISORY  READ 2567199 103:01:3960269612 128 128").unwrap();
        assert!(!posix.flock);
    }
}
