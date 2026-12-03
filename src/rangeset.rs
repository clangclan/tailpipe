//! Set of disjoint half-open byte ranges, used to track which parts of a file were written.

use std::collections::BTreeMap;

#[derive(Debug, Default, Clone)]
pub struct RangeSet {
    map: BTreeMap<u64, u64>, // start -> end (exclusive)
}

impl RangeSet {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, mut start: u64, mut end: u64) {
        if start >= end {
            return;
        }
        if let Some((&ps, &pe)) = self.map.range(..=start).next_back()
            && pe >= start
        {
            start = ps;
            end = end.max(pe);
            self.map.remove(&ps);
        }
        while let Some((&ns, &ne)) = self.map.range(start..).next() {
            if ns > end {
                break;
            }
            end = end.max(ne);
            self.map.remove(&ns);
        }
        self.map.insert(start, end);
    }

    /// End of the contiguous run that covers `origin` (or `origin` if it is not covered).
    pub fn contiguous_from(&self, origin: u64) -> u64 {
        match self.map.range(..=origin).next_back() {
            Some((_, &e)) if e > origin => e,
            _ => origin,
        }
    }

    pub fn total(&self) -> u64 {
        self.map.iter().map(|(s, e)| e - s).sum()
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_and_tracks_watermark() {
        let mut r = RangeSet::new();
        r.insert(10, 20);
        assert_eq!(r.contiguous_from(0), 0);
        r.insert(30, 40);
        r.insert(0, 10);
        assert_eq!(r.contiguous_from(0), 20);
        assert_eq!(r.len(), 2);
        r.insert(20, 30);
        assert_eq!(r.contiguous_from(0), 40);
        assert_eq!(r.len(), 1);
        r.insert(5, 15); // overlap inside
        assert_eq!(r.len(), 1);
        assert_eq!(r.total(), 40);
        r.insert(50, 60);
        r.insert(45, 55);
        r.insert(40, 45);
        assert_eq!(r.contiguous_from(0), 60);
        assert_eq!(r.len(), 1);
    }

    #[test]
    fn out_of_order_blocks() {
        let mut r = RangeSet::new();
        for i in [3u64, 1, 0, 2, 5, 4] {
            r.insert(i * 4, i * 4 + 4);
        }
        assert_eq!(r.contiguous_from(0), 24);
        assert_eq!(r.len(), 1);
    }
}
