//! Read-ahead across the files of one directory.
//!
//! A reader that opens the files of a directory one after another, as `cp -r` does, waits for
//! one server round trip per file. When two opens in a directory are close in listing order,
//! the next files of the listing are fetched before the reader asks for them, so that the
//! waits overlap. A single open fetches nothing ahead. A directory whose read-ahead found a
//! file too large to keep gets no more read-ahead.

use std::{collections::HashMap, ops::Range};

/// Most directories followed at once; more clear the record.
const DIRS: usize = 64;

#[derive(Debug)]
pub(crate) struct Ahead {
    window: usize,
    dirs: HashMap<u64, Run>,
}

#[derive(Debug, Clone, Copy)]
struct Run {
    last: usize,
    next: usize,
    stopped: bool,
}

impl Ahead {
    /// Fetches at most `window` files ahead of the last open; 0 turns read-ahead off.
    pub(crate) fn new(window: usize) -> Self {
        Self {
            window,
            dirs: HashMap::new(),
        }
    }

    /// The listing position after the last open in `dir`, where the next open likely is.
    pub(crate) fn hint(&self, dir: u64) -> Option<usize> {
        self.dirs.get(&dir).map(|r| r.last + 1)
    }

    /// Records an open of entry `i` of the `len` entries of `dir`, and returns the entries to
    /// fetch now. Each entry is returned once per run of close opens.
    pub(crate) fn open(&mut self, dir: u64, i: usize, len: usize) -> Range<usize> {
        if self.window == 0 {
            return 0..0;
        }
        if let Some(r) = self.dirs.get_mut(&dir) {
            if !r.stopped && i.abs_diff(r.last) <= self.window {
                let start = r.next.max(i + 1);
                let end = (i + 1 + self.window).min(len);
                r.last = i;
                r.next = r.next.max(end);
                return start..end.max(start);
            }
            *r = Run {
                last: i,
                next: i + 1,
                stopped: r.stopped,
            };
            return 0..0;
        }
        if self.dirs.len() >= DIRS {
            self.dirs.clear();
        }
        self.dirs.insert(
            dir,
            Run {
                last: i,
                next: i + 1,
                stopped: false,
            },
        );
        0..0
    }

    /// Stops read-ahead in `dir`.
    pub(crate) fn stop(&mut self, dir: u64) {
        if let Some(r) = self.dirs.get_mut(&dir) {
            r.stopped = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sequential_opens_fetch_each_next_file_once() {
        let mut a = Ahead::new(3);
        assert_eq!(a.open(7, 0, 10), 0..0, "one open fetches nothing");
        assert_eq!(a.open(7, 1, 10), 2..5);
        assert_eq!(a.open(7, 2, 10), 5..6);
        assert_eq!(a.open(7, 3, 10), 6..7);
        assert_eq!(a.open(7, 5, 10), 7..9, "a gap within the window");
        assert_eq!(a.open(7, 8, 10), 9..10);
        assert_eq!(a.open(7, 9, 10), 10..10, "the end of the listing");
        assert_eq!(a.hint(7), Some(10));
    }

    #[test]
    fn a_jump_starts_a_new_run() {
        let mut a = Ahead::new(2);
        a.open(1, 0, 100);
        assert_eq!(a.open(1, 1, 100), 2..4);
        assert_eq!(a.open(1, 50, 100), 0..0);
        assert_eq!(a.open(1, 51, 100), 52..54);
        assert_eq!(
            a.open(1, 50, 100),
            54..54,
            "a step back fetches nothing new"
        );
    }

    #[test]
    fn directories_are_followed_apart() {
        let mut a = Ahead::new(2);
        a.open(1, 0, 10);
        a.open(2, 5, 10);
        assert_eq!(a.open(1, 1, 10), 2..4);
        assert_eq!(a.open(2, 6, 10), 7..9);
        assert_eq!(a.hint(3), None);
    }

    #[test]
    fn a_stopped_directory_fetches_nothing() {
        let mut a = Ahead::new(2);
        a.open(1, 0, 10);
        a.open(1, 1, 10);
        a.stop(1);
        assert_eq!(a.open(1, 2, 10), 0..0);
        assert_eq!(a.open(1, 3, 10), 0..0);
        assert_eq!(a.open(1, 9, 10), 0..0, "a new run stays stopped");
    }

    #[test]
    fn window_zero_is_off() {
        let mut a = Ahead::new(0);
        a.open(1, 0, 10);
        assert_eq!(a.open(1, 1, 10), 0..0);
    }

    #[test]
    fn the_record_is_bounded() {
        let mut a = Ahead::new(2);
        for d in 0..DIRS as u64 {
            a.open(d, 0, 10);
        }
        assert!(a.hint(0).is_some());
        a.open(DIRS as u64, 0, 10);
        assert_eq!(a.hint(0), None, "full: cleared");
        assert!(a.hint(DIRS as u64).is_some());
    }
}
