//! Letting small requests run ahead of a large one that is waiting, when they
//! cannot delay it.
//!
//! The reader at the head of the queue holds the allocator while it waits, and
//! today's holders must end before it fits. Some free slots may be more than it
//! will need by then: with a pool of 30, a holder of 24 and a request for 22
//! waiting, the 6 free slots are no use to it, since once the 24 end it has 30
//! to choose from. This is the backfilling of batch schedulers (EASY), except
//! that they rely on each job's declared run time and nothing here knows one.
//! So [`spare`] asks for more: the slots the head can do without *whichever*
//! holders finish first, in whatever order. When there are none, everyone
//! waits behind the head.
//!
//! The guarantee is the head's alone. A request further back can be overtaken
//! until its turn comes, and then has the same guarantee.
//!
//! ## Protocol
//!
//! `<lockfile>.backfill` holds the head's *offer*: its pid and the slots it can
//! spare, which it leaves unlocked. The lock on that file guards the offer and
//! the offered slots together: the head changes either, and a backfiller takes
//! offered slots, only while holding it. So a slot a holder has just released,
//! which nobody holds until the head's next sweep, is never mistaken for a
//! spare one.
//!
//! An offer counts only while its writer holds the allocator, which
//! `/proc/locks` says. One left by a head that was served or killed is ignored,
//! as is a file nobody wrote, so there is nothing to clean up. A binary without
//! backfilling neither makes offers nor takes them; it queues as before.
//!
//! An offer stays good however old it is: it was worked out for any order of
//! the holders ending, and what is taken from it cannot exceed it.

use std::fs::File;
use std::io;

/// Which holder has each slot, by the pid that took the lock (one `flock` run
/// takes all of a holder's slots); `None` for a slot nobody is known to hold.
pub type Owners = Vec<Option<i32>>;

/// The slots a request for `need` can do without, with `free` slots free (fewer
/// than `need`) and holders of these `sizes` running.
///
/// The request fits once the holders that have ended bring `free` up to `need`.
/// The answer is the least any such set of holders brings it over by, so after
/// giving that many away every one of those sets still suffices.
pub fn spare(free: usize, sizes: &[usize], need: usize) -> usize {
    let total: usize = sizes.iter().sum();
    let mut reachable = vec![false; total + 1];
    reachable[0] = true;
    for &size in sizes {
        for sum in (size..=total).rev() {
            reachable[sum] |= reachable[sum - size];
        }
    }
    (0..=total)
        .filter(|&sum| reachable[sum])
        .find_map(|sum| (free + sum).checked_sub(need))
        .map_or(0, |over| over.min(free))
}

/// The groups of `free` a head needing `need` slots can offer.
///
/// `free` and the rest of `groups` partition the pool; `free` is what the head
/// can lock. Nothing is offered unless each other group belongs to one known
/// holder: a core shared by two holders is only free when both end, which
/// [`spare`] does not model.
pub fn offer(
    groups: &[Vec<usize>],
    free: &[usize],
    need: usize,
    owners: &Owners,
) -> Vec<Vec<usize>> {
    let mut sizes = std::collections::BTreeMap::<i32, usize>::new();
    let mut idle: Vec<&Vec<usize>> = Vec::new();
    for group in groups {
        if free.contains(&group[0]) {
            idle.push(group);
            continue;
        }
        let owner = owners[group[0]];
        let Some(pid) = owner.filter(|_| group.iter().all(|&i| owners[i] == owner)) else {
            return Vec::new();
        };
        *sizes.entry(pid).or_default() += group.len();
    }
    let sizes: Vec<usize> = sizes.into_values().collect();
    let mut left = spare(free.len(), &sizes, need);
    // From the far end: the allocator fills the pool from the low slots.
    idle.into_iter()
        .rev()
        .filter(|group| {
            let fits = group.len() <= left;
            left -= if fits { group.len() } else { 0 };
            fits
        })
        .cloned()
        .collect()
}

/// What a head has published: who it is and which slots it can spare.
#[derive(Debug, PartialEq, Eq)]
pub struct Offer {
    pub pid: i32,
    pub slots: Vec<usize>,
}

impl Offer {
    fn parse(text: &str) -> Option<Self> {
        // The end marker makes a half-written offer no offer.
        let mut words = text.strip_suffix(" end\n")?.split(' ');
        let pid = words.next()?.parse().ok()?;
        let slots = words.map(str::parse).collect::<Result<_, _>>().ok()?;
        Some(Offer { pid, slots })
    }

    fn render(&self) -> String {
        let slots: String = self.slots.iter().map(|i| format!(" {i}")).collect();
        format!("{}{slots} end\n", self.pid)
    }

    pub fn read(file: &File) -> Option<Self> {
        use std::io::{Read as _, Seek as _};
        let mut file = file;
        file.rewind().ok()?;
        let mut text = String::new();
        file.read_to_string(&mut text).ok()?;
        Self::parse(&text)
    }

    /// Publish it in place of the last one. The caller holds the file's lock.
    pub fn write(&self, file: &File) -> io::Result<()> {
        use std::io::{Seek as _, Write as _};
        let mut file = file;
        file.set_len(0)?;
        file.rewind()?;
        file.write_all(self.render().as_bytes())
    }
}

/// The pid that took the lock held on each of `files`; `None` when it can't be told.
#[cfg(target_os = "linux")]
pub fn owners(files: &[&File]) -> Option<Owners> {
    use crate::locks;
    use std::collections::HashMap;

    let keys: Vec<locks::FileKey> = files
        .iter()
        .map(|file| Some(locks::file_key(&file.metadata().ok()?)))
        .collect::<Option<_>>()?;
    let owners = |locks: &[locks::LockLine]| -> Owners {
        let held: HashMap<locks::FileKey, i32> = locks
            .iter()
            .filter(|l| !l.blocked)
            .map(|l| (l.file, l.pid))
            .collect();
        keys.iter().map(|key| held.get(key).copied()).collect()
    };
    // A head that took a held slot for nobody's would offer nothing, and not
    // look again until something else is free.
    let locks = locks::read_flocks(|locks| owners(locks).iter().all(Option::is_some)).ok()?;
    Some(owners(&locks))
}

/// Without `/proc/locks` nobody's holding is known, so nothing is offered or taken.
#[cfg(not(target_os = "linux"))]
pub fn owners(_files: &[&File]) -> Option<Owners> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn six_slots_beside_a_24_are_no_use_to_a_22() {
        assert_eq!(spare(6, &[24], 22), 6);
    }

    #[test]
    fn a_request_that_needs_everything_that_ends_spares_nothing() {
        assert_eq!(spare(6, &[24], 30), 0);
        // The 16 ending brings exactly enough, though the 20 would bring more.
        assert_eq!(spare(6, &[20, 16], 22), 0);
        assert_eq!(spare(6, &[], 22), 0, "nobody to wait for");
    }

    /// For every small pool: what is spared never makes a set of ended holders
    /// that was enough fall short, and one slot more would.
    #[test]
    fn spare_is_the_most_that_delays_the_head_in_no_order() {
        let mut checked = 0;
        for code in 0..6_usize.pow(4) {
            let sizes: Vec<usize> = (0..4)
                .map(|d| code / 6_usize.pow(d) % 6)
                .filter(|&s| s > 0)
                .collect();
            for free in 0..6 {
                for need in free + 1..=free + sizes.iter().sum::<usize>() {
                    let enough = |given: usize| {
                        (0..1_usize << sizes.len()).all(|ended| {
                            let back: usize = (0..sizes.len())
                                .filter(|i| ended >> i & 1 == 1)
                                .map(|i| sizes[i])
                                .sum();
                            free + back < need || free - given + back >= need
                        })
                    };
                    let given = spare(free, &sizes, need);
                    assert!(enough(given), "{free} free, {sizes:?}, need {need}");
                    assert!(
                        given == free || !enough(given + 1),
                        "{free} free, {sizes:?}, need {need}: {given} is not the most"
                    );
                    checked += 1;
                }
            }
        }
        assert!(checked > 10_000);
    }

    #[test]
    fn an_offer_is_whole_groups_within_what_can_be_spared() {
        let cores: Vec<Vec<usize>> = (0..4).map(|i| vec![i, i + 4]).collect();
        // Slots 0-1 and 4-5 are held by pid 7; the head can lock the rest.
        let mut owners = vec![None; 8];
        for i in [0, 1, 4, 5] {
            owners[i] = Some(7);
        }
        let free = [2, 6, 3, 7];
        // 4 free + 4 back - 5 = 3 spare, which is one core.
        assert_eq!(offer(&cores, &free, 5, &owners), vec![vec![3, 7]]);
        // A core whose threads have two holders frees up only with both.
        owners[4] = Some(8);
        assert!(offer(&cores, &free, 5, &owners).is_empty());
        // Nobody known to hold it: nothing can be promised.
        owners[4] = None;
        assert!(offer(&cores, &free, 5, &owners).is_empty());
    }

    #[test]
    fn an_offer_round_trips_and_a_torn_one_is_none() {
        let offer = Offer {
            pid: 42,
            slots: vec![3, 7, 12],
        };
        let text = offer.render();
        assert_eq!(Offer::parse(&text), Some(offer));
        for cut in 0..text.len() {
            assert_eq!(Offer::parse(&text[..cut]), None, "{:?}", &text[..cut]);
        }
    }
}
