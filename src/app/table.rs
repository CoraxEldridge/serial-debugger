//! Group events for display only. Original order and raw bytes stay in SQLite.
use crate::console::Row;
use std::collections::VecDeque;

#[derive(Default)]
pub(super) struct Table {
    starts: VecDeque<u64>,
    end: u64,
}
impl Table {
    pub fn len(&self) -> usize {
        self.starts.len()
    }
    // Return counts removed from the front, invalidated at the tail and appended.
    pub fn update(&mut self, events: &VecDeque<Row>, reset: bool) -> (usize, usize, usize) {
        let old = self.len();
        let Some(first) = events.front() else {
            self.starts.clear();
            self.end = 0;
            return (old, 0, 0);
        };
        let base = first.seq;
        let end = base + events.len() as u64;
        if reset || self.end <= base || self.end > end {
            self.starts.clear();
            self.end = base;
        }
        while self.starts.front().is_some_and(|n| *n < base) {
            self.starts.pop_front();
        }
        // Losing one event of a pair may change subsequent pairs.
        if self.starts.front() != Some(&base) {
            self.starts.clear();
            self.end = base;
        }
        let removed = old - self.len();
        let mut changed = 0;
        if self.end < end && self.starts.back().is_some_and(|n| *n + 1 == self.end) {
            self.starts.pop_back();
            self.end -= 1;
            changed = 1;
        }
        let kept = self.len();
        while self.end < end {
            let i = (self.end - base) as usize;
            let a = &events[i];
            self.starts.push_back(self.end);
            let pair = events
                .get(i + 1)
                .is_some_and(|b| a.time == b.time && a.rx.is_some() != b.rx.is_some());
            self.end += if pair { 2 } else { 1 };
        }
        (removed, changed, self.len() - kept)
    }
    pub fn get<'a>(
        &self,
        events: &'a VecDeque<Row>,
        idx: usize,
    ) -> Option<(&'a Row, Option<&'a Row>)> {
        let start = *self.starts.get(idx)?;
        let i = start.checked_sub(events.front()?.seq)? as usize;
        let end = self.starts.get(idx + 1).copied().unwrap_or(self.end);
        Some((
            events.get(i)?,
            if end == start + 2 {
                events.get(i + 1)
            } else {
                None
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::console::Console;
    #[test]
    fn adjacent_opposite_directions_pair_across_frames() {
        let mut c = Console::default();
        let mut t = Table::default();
        c.push_rx_at(b"a\nb\n", "t");
        assert_eq!(t.update(&c.rows, false), (0, 0, 2));
        c.push_tx_at(b"c", "t");
        assert_eq!(t.update(&c.rows, false), (0, 1, 1));
        assert!(t.get(&c.rows, 1).unwrap().1.unwrap().tx.is_some());
        c.push_tx_at(b"d", "t");
        c.push_rx_at(b"e\n", "u");
        t.update(&c.rows, false);
        assert_eq!(t.len(), 4);
    }
    #[test]
    fn eviction_and_reset_keep_both_directions() {
        let mut c = Console::default();
        let mut t = Table::default();
        c.max_rows = 2;
        c.push_tx_at(b"x", "t");
        c.push_rx_at(b"a\n", "t");
        t.update(&c.rows, true);
        assert_eq!(t.len(), 1);
        c.push_rx_at(b"b\n", "t");
        t.update(&c.rows, false);
        assert_eq!(t.len(), 2);
        c.clear();
        t.update(&c.rows, false);
        assert_eq!(t.len(), 0);
    }
}
