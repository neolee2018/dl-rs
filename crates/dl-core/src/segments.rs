//! The segment plan: IDM-style dynamic splitting.
//!
//! Every segment tracks two cursors:
//! * `claimed`  - bytes a worker has reserved (used for bounds and splits)
//! * `written`  - bytes actually written to disk (what gets persisted)
//!
//! A worker reserves before it writes and commits after, so a split can
//! never hand out bytes that an in-flight write is about to cover, and the
//! state file never records bytes that are not on disk yet.

pub type WorkerId = usize;

#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    pub start: u64,
    pub end: u64, // exclusive
    pub claimed: u64,
    pub written: u64,
    pub owner: Option<WorkerId>,
}

impl Segment {
    fn remaining(&self) -> u64 {
        self.end - self.claimed
    }
    fn complete(&self) -> bool {
        self.written >= self.end
    }
}

#[derive(Debug)]
pub struct Plan {
    segs: Vec<Segment>,
    min_split: u64,
    total: u64,
}

/// What a worker should fetch next.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Work {
    pub idx: usize,
    pub from: u64,
    pub to: u64, // exclusive, at the time of assignment (may shrink later)
}

impl Plan {
    /// A fresh download: one segment covering the file, owned by the
    /// worker that already holds the probe connection.
    pub fn fresh(total: u64, min_split: u64, first: WorkerId) -> Self {
        let seg = Segment {
            start: 0,
            end: total,
            claimed: 0,
            written: 0,
            owner: Some(first),
        };
        Self {
            segs: vec![seg],
            min_split: min_split.max(1),
            total,
        }
    }

    pub fn from_saved(total: u64, min_split: u64, saved: &[[u64; 3]]) -> Self {
        let segs = saved
            .iter()
            .map(|&[s, e, w]| Segment {
                start: s,
                end: e,
                claimed: w,
                written: w,
                owner: None,
            })
            .collect();
        Self {
            segs,
            min_split: min_split.max(1),
            total,
        }
    }

    pub fn total(&self) -> u64 {
        self.total
    }

    pub fn written_total(&self) -> u64 {
        self.segs.iter().map(|s| s.written - s.start).sum()
    }

    pub fn is_complete(&self) -> bool {
        self.segs.iter().all(Segment::complete)
    }

    pub fn snapshot(&self) -> Vec<[u64; 3]> {
        self.segs
            .iter()
            .map(|s| [s.start, s.end, s.written])
            .collect()
    }

    /// Is there anything a new worker could pick up right now?
    pub fn has_work(&self) -> bool {
        self.segs.iter().any(|s| s.owner.is_none() && !s.complete())
            || self
                .segs
                .iter()
                .any(|s| s.owner.is_some() && s.remaining() >= 2 * self.min_split)
    }

    /// Range currently owned by `w`, if any (used for worker #0 which
    /// already has an open stream from the probe).
    pub fn owned_by(&self, w: WorkerId) -> Option<Work> {
        self.segs.iter().enumerate().find_map(|(i, s)| {
            (s.owner == Some(w) && !s.complete()).then_some(Work {
                idx: i,
                from: s.claimed,
                to: s.end,
            })
        })
    }

    /// Give `w` something to do: an orphaned segment first, otherwise
    /// split the busy segment with the most bytes left.
    pub fn take_work(&mut self, w: WorkerId) -> Option<Work> {
        // 1. orphaned (from resume or a failed worker): pick the largest
        if let Some((i, _)) = self
            .segs
            .iter()
            .enumerate()
            .filter(|(_, s)| s.owner.is_none() && !s.complete())
            .max_by_key(|(_, s)| s.remaining())
        {
            let s = &mut self.segs[i];
            s.owner = Some(w);
            s.claimed = s.written;
            return Some(Work {
                idx: i,
                from: s.claimed,
                to: s.end,
            });
        }
        // 2. split the largest busy segment in half
        let (i, _) = self
            .segs
            .iter()
            .enumerate()
            .filter(|(_, s)| s.owner.is_some() && s.remaining() >= 2 * self.min_split)
            .max_by_key(|(_, s)| s.remaining())?;
        let s = &mut self.segs[i];
        let mid = s.claimed + s.remaining() / 2;
        let old_end = s.end;
        s.end = mid;
        self.segs.push(Segment {
            start: mid,
            end: old_end,
            claimed: mid,
            written: mid,
            owner: Some(w),
        });
        Some(Work {
            idx: self.segs.len() - 1,
            from: mid,
            to: old_end,
        })
    }

    /// Reserve up to `want` bytes at the segment's claim cursor.
    /// Returns `(offset, allowed)`; `allowed == 0` means the segment is
    /// finished (or was split away) and the worker should move on.
    pub fn reserve(&mut self, idx: usize, w: WorkerId, want: u64) -> (u64, u64) {
        let s = &mut self.segs[idx];
        if s.owner != Some(w) {
            return (s.claimed, 0);
        }
        let allowed = want.min(s.remaining());
        let off = s.claimed;
        s.claimed += allowed;
        (off, allowed)
    }

    /// Mark bytes up to `upto` as durably handed to the OS.
    pub fn commit(&mut self, idx: usize, upto: u64) {
        let s = &mut self.segs[idx];
        debug_assert!(upto <= s.claimed);
        s.written = s.written.max(upto);
    }

    /// The worker stops (finished, failed or replaced). Unwritten claims
    /// are returned to the pool.
    pub fn release(&mut self, idx: usize, w: WorkerId) {
        let s = &mut self.segs[idx];
        if s.owner == Some(w) {
            s.owner = None;
            s.claimed = s.written;
        }
    }

    /// `idx` is fully claimed by `w`; if the segment right after it is idle
    /// and untouched, hand it to `w` so the same connection keeps streaming.
    pub fn continue_into_next(&mut self, idx: usize, w: WorkerId) -> Option<usize> {
        let cur = &self.segs[idx];
        if cur.owner != Some(w) || cur.claimed < cur.end {
            return None;
        }
        let end = cur.end;
        let j = self.segs.iter().position(|s| {
            s.start == end && s.owner.is_none() && s.written == s.start && !s.complete()
        })?;
        self.segs[idx].owner = None;
        let s = &mut self.segs[j];
        s.owner = Some(w);
        s.claimed = s.written;
        Some(j)
    }

    pub fn segment_done(&self, idx: usize) -> bool {
        self.segs[idx].claimed >= self.segs[idx].end
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const MB: u64 = 1024 * 1024;

    #[test]
    fn split_halves_largest() {
        let mut p = Plan::fresh(100 * MB, MB, 0);
        let w1 = p.take_work(1).unwrap();
        assert_eq!((w1.from, w1.to), (50 * MB, 100 * MB));
        let w2 = p.take_work(2).unwrap(); // both halves equal; one of them is split
        assert_eq!(w2.to - w2.from, 25 * MB);
        assert!(p.take_work(3).is_some());
        // segments must tile [0, total) with no gaps or overlap
        let mut snap = p.snapshot();
        snap.sort();
        let mut pos = 0;
        for [s, e, _] in snap {
            assert_eq!(s, pos);
            pos = e;
        }
        assert_eq!(pos, 100 * MB);
    }

    #[test]
    fn split_respects_claimed_bytes() {
        let mut p = Plan::fresh(10 * MB, MB, 0);
        let (off, n) = p.reserve(0, 0, 6 * MB);
        assert_eq!((off, n), (0, 6 * MB));
        let w = p.take_work(1).unwrap();
        assert_eq!(w.from, 8 * MB); // split from the claim cursor, not from 0
        let (_, n) = p.reserve(0, 0, 10 * MB);
        assert_eq!(n, 2 * MB); // old owner may only finish up to the new end
    }

    #[test]
    fn no_split_below_min() {
        let mut p = Plan::fresh(3 * MB, 2 * MB, 0);
        assert!(p.take_work(1).is_none());
    }

    #[test]
    fn release_returns_unwritten_bytes() {
        let mut p = Plan::fresh(10 * MB, MB, 0);
        p.reserve(0, 0, 4 * MB);
        p.commit(0, 3 * MB);
        p.release(0, 0);
        let w = p.take_work(5).unwrap();
        assert_eq!(w.from, 3 * MB);
        assert_eq!(p.written_total(), 3 * MB);
    }

    #[test]
    fn resume_from_saved() {
        let p = Plan::from_saved(10, 1, &[[0, 5, 5], [5, 10, 7]]);
        assert_eq!(p.written_total(), 7);
        assert!(!p.is_complete());
        let mut p = p;
        let w = p.take_work(0).unwrap();
        assert_eq!((w.idx, w.from, w.to), (1, 7, 10));
    }

    #[test]
    fn rolls_into_idle_neighbour_only() {
        let mut p = Plan::fresh(10 * MB, MB, 0);
        let w = p.take_work(1).unwrap(); // [5M,10M) to worker 1
        p.release(w.idx, 1); // worker 1 left without writing
        p.reserve(0, 0, 5 * MB);
        p.commit(0, 5 * MB);
        assert_eq!(p.continue_into_next(0, 0), Some(w.idx));
        assert_eq!(p.reserve(w.idx, 0, MB), (5 * MB, MB));
        // a neighbour owned by someone else is not taken
        let mut p = Plan::fresh(10 * MB, MB, 0);
        p.take_work(1).unwrap();
        p.reserve(0, 0, 5 * MB);
        assert_eq!(p.continue_into_next(0, 0), None);
    }

    #[test]
    fn stale_owner_gets_nothing() {
        let mut p = Plan::fresh(10 * MB, MB, 0);
        p.release(0, 0);
        assert_eq!(p.reserve(0, 0, MB).1, 0);
    }
}
