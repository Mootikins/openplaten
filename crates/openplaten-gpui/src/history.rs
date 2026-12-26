//! Bounded Undo/Redo history stack for Deck Console (`SceneDocument`) and Meta-Widget Studio
//! (`MetaWidgetTemplate`).

use std::collections::VecDeque;

/// Default maximum undo history depth (50 steps).
pub const DEFAULT_HISTORY_CAPACITY: usize = 50;

/// Bounded, deduplicating Undo/Redo stack storing immutable state snapshots.
#[derive(Debug, Clone)]
pub struct UndoHistory<T> {
    undo_stack: VecDeque<T>,
    redo_stack: Vec<T>,
    capacity: usize,
}

impl<T> Default for UndoHistory<T> {
    fn default() -> Self {
        Self::new(DEFAULT_HISTORY_CAPACITY)
    }
}

impl<T> UndoHistory<T> {
    /// Construct a new bounded [`UndoHistory`] with at least capacity `1`.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            undo_stack: VecDeque::with_capacity(cap),
            redo_stack: Vec::new(),
            capacity: cap,
        }
    }

    /// Number of available undo steps.
    #[must_use]
    pub fn undo_len(&self) -> usize {
        self.undo_stack.len()
    }

    /// Returns `true` if an undo step is available.
    #[must_use]
    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    /// Returns `true` if a redo step is available.
    #[must_use]
    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    /// Clear both undo and redo stacks (e.g. when loading an unrelated template).
    pub fn clear(&mut self) {
        self.undo_stack.clear();
        self.redo_stack.clear();
    }
}

impl<T: Clone + PartialEq> UndoHistory<T> {
    /// Push a pre-mutation snapshot onto the undo stack, discarding any pending redo branch.
    /// Identical consecutive snapshots are coalesced so no-op actions do not waste history slots.
    pub fn push_snapshot(&mut self, before: T) {
        if self.undo_stack.back() == Some(&before) {
            self.redo_stack.clear();
            return;
        }
        if self.undo_stack.len() >= self.capacity {
            self.undo_stack.pop_front();
        }
        self.undo_stack.push_back(before);
        self.redo_stack.clear();
    }

    /// Pop the previous snapshot, pushing `current` onto the redo stack.
    pub fn undo(&mut self, current: T) -> Option<T> {
        let prev = self.undo_stack.pop_back()?;
        if self.redo_stack.len() >= self.capacity {
            self.redo_stack.remove(0);
        }
        self.redo_stack.push(current);
        Some(prev)
    }

    /// Pop the next snapshot from the redo stack, pushing `current` back onto the undo stack.
    pub fn redo(&mut self, current: T) -> Option<T> {
        let next = self.redo_stack.pop()?;
        if self.undo_stack.len() >= self.capacity {
            self.undo_stack.pop_front();
        }
        self.undo_stack.push_back(current);
        Some(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn undo_redo_roundtrips_and_clears_redo_on_new_branch() {
        let mut hist = UndoHistory::new(50);
        let mut val = 10;

        hist.push_snapshot(val);
        val = 20;
        hist.push_snapshot(val);
        val = 30;

        assert_eq!(hist.undo_len(), 2);
        assert!(!hist.can_redo());

        val = hist.undo(val).expect("undo to 20");
        assert_eq!(val, 20);
        assert!(hist.can_redo());

        val = hist.undo(val).expect("undo to 10");
        assert_eq!(val, 10);
        assert!(!hist.can_undo());
        assert_eq!(hist.undo(val), None);

        val = hist.redo(val).expect("redo to 20");
        assert_eq!(val, 20);

        // New edit after undo discards the old redo branch (`30`)
        hist.push_snapshot(val);
        val = 99;
        assert!(!hist.can_redo());
        assert_eq!(hist.redo(val), None);
        assert_eq!(hist.undo(val), Some(20));
    }

    #[test]
    fn undo_history_enforces_50_step_cap_and_deduplicates_identical_snapshots() {
        let mut hist = UndoHistory::default();
        for step in 0..80 {
            hist.push_snapshot(step);
        }
        assert_eq!(hist.undo_len(), DEFAULT_HISTORY_CAPACITY);

        // Duplicate consecutive snapshot does not grow stack
        hist.push_snapshot(79);
        assert_eq!(hist.undo_len(), DEFAULT_HISTORY_CAPACITY);

        // Oldest retained snapshot is `30` (80 - 50)
        let mut cur = 80;
        let mut popped = Vec::new();
        while let Some(prev) = hist.undo(cur) {
            popped.push(prev);
            cur = prev;
        }
        assert_eq!(popped.len(), DEFAULT_HISTORY_CAPACITY);
        assert_eq!(popped.first().copied(), Some(79));
        assert_eq!(popped.last().copied(), Some(30));
    }
}
