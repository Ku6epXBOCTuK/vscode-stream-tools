use std::collections::{BTreeSet, VecDeque};
use std::path::{Path, PathBuf};

pub struct Queue {
    tracks: Vec<PathBuf>,
    pending: VecDeque<PathBuf>,
    played: BTreeSet<PathBuf>,
    last: Option<PathBuf>,
    shuffle: bool,
}

impl Queue {
    pub fn new(tracks: Vec<PathBuf>, shuffle: bool, last: Option<PathBuf>) -> Self {
        let mut queue = Self {
            tracks,
            pending: VecDeque::new(),
            played: BTreeSet::new(),
            last,
            shuffle,
        };
        queue.refill();
        queue
    }

    pub fn next(&mut self) -> Option<PathBuf> {
        if self.pending.is_empty() {
            self.refill();
        }
        let track = self.pending.pop_front()?;
        self.played.insert(track.clone());
        self.last = Some(track.clone());
        Some(track)
    }

    pub fn remove(&mut self, track: &Path) -> bool {
        let before = self.tracks.len();
        self.tracks.retain(|path| path != track);
        self.pending.retain(|path| path != track);
        self.played.remove(track);
        self.tracks.len() != before
    }

    pub fn rewind(&mut self) {
        let Some(last) = self.last.clone() else {
            return;
        };
        if self.played.remove(&last) {
            self.pending.push_front(last);
        }
    }

    pub fn set_shuffle(&mut self, shuffle: bool) {
        if self.shuffle == shuffle {
            return;
        }
        self.shuffle = shuffle;
        self.reorder();
    }

    pub fn reconcile(&mut self, tracks: Vec<PathBuf>) {
        self.tracks = tracks;
        self.reorder();
    }

    pub fn len(&self) -> usize {
        self.tracks.len()
    }

    fn refill(&mut self) {
        self.played.clear();
        self.reorder();
    }

    fn reorder(&mut self) {
        let mut pending: Vec<PathBuf> = self
            .tracks
            .iter()
            .filter(|track| !self.played.contains(*track))
            .cloned()
            .collect();
        if self.shuffle {
            fastrand::shuffle(pending.as_mut_slice());
            let full_round = pending.len() == self.tracks.len();
            if full_round && pending.len() > 1 && pending.first() == self.last.as_ref() {
                pending.swap(0, 1);
            }
        }
        self.pending = pending.into();
    }
}

#[derive(Debug)]
pub struct Rotation {
    index: usize,
    misses: usize,
}

impl Rotation {
    pub fn new(index: usize) -> Self {
        Self { index, misses: 0 }
    }

    pub fn index(&self) -> usize {
        self.index
    }

    pub fn set_index(&mut self, index: usize) {
        self.index = index;
    }

    pub fn clamp(&mut self, count: usize) {
        if count > 0 && self.index >= count {
            self.index = count - 1;
        }
    }

    pub fn restart(&mut self, index: usize) {
        self.index = index;
        self.misses = 0;
    }

    pub fn wake(&mut self) {
        self.misses = 0;
    }

    pub fn played(&mut self) {
        self.misses = 0;
    }

    pub fn exhausted(&self, count: usize) -> bool {
        count == 0 || self.misses >= count
    }

    pub fn miss(&mut self, count: usize) -> Option<usize> {
        if count == 0 {
            return None;
        }
        self.misses += 1;
        if self.misses >= count {
            return None;
        }
        self.index = (self.index + 1) % count;
        Some(self.index)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(name: &str) -> PathBuf {
        PathBuf::from(name)
    }

    #[test]
    fn a_shuffled_round_contains_each_track_once() {
        let tracks: Vec<PathBuf> = ["a", "b", "c", "d", "e"]
            .iter()
            .copied()
            .map(track)
            .collect();
        let mut queue = Queue::new(tracks.clone(), true, None);

        let mut round: Vec<PathBuf> = (0..tracks.len())
            .map(|_| queue.next().expect("track"))
            .collect();
        round.sort();
        let mut expected = tracks;
        expected.sort();

        assert_eq!(round, expected);

        let mut next_round: Vec<PathBuf> = (0..expected.len())
            .map(|_| queue.next().expect("track"))
            .collect();
        next_round.sort();
        assert_eq!(next_round, expected);
    }

    #[test]
    fn a_new_shuffled_round_never_starts_with_the_last_track() {
        let tracks: Vec<PathBuf> = ["a", "b"].iter().copied().map(track).collect();
        let mut queue = Queue::new(tracks, true, Some(track("b")));

        assert_eq!(queue.next(), Some(track("a")));
        assert_eq!(queue.next(), Some(track("b")));
        assert_eq!(queue.next(), Some(track("a")));
        assert_eq!(queue.next(), Some(track("b")));
    }

    #[test]
    fn a_removed_track_does_not_return_in_later_rounds() {
        let tracks: Vec<PathBuf> = ["a", "b", "c"].iter().copied().map(track).collect();
        let mut queue = Queue::new(tracks, false, None);
        queue.remove(&track("b"));

        let played: Vec<PathBuf> = (0..6).map(|_| queue.next().expect("track")).collect();

        assert!(!played.contains(&track("b")));
        assert_eq!(
            played,
            vec![
                track("a"),
                track("c"),
                track("a"),
                track("c"),
                track("a"),
                track("c")
            ]
        );
    }

    #[test]
    fn rewinding_a_selected_track_replays_it() {
        let mut queue = Queue::new(vec![track("a"), track("b")], false, None);

        assert_eq!(queue.next(), Some(track("a")));
        queue.rewind();
        queue.rewind();

        assert_eq!(queue.next(), Some(track("a")));
        assert_eq!(queue.next(), Some(track("b")));
    }

    #[test]
    fn switching_shuffle_keeps_the_unplayed_set() {
        let tracks: Vec<PathBuf> = ["a", "b", "c", "d", "e"]
            .iter()
            .copied()
            .map(track)
            .collect();
        let mut queue = Queue::new(tracks.clone(), true, None);
        let played: Vec<PathBuf> = (0..2).map(|_| queue.next().expect("track")).collect();

        queue.set_shuffle(false);
        let rest: Vec<PathBuf> = (0..3).map(|_| queue.next().expect("track")).collect();

        let mut all = played;
        all.extend(rest);
        all.sort();
        assert_eq!(all, tracks);
    }

    #[test]
    fn a_sequential_round_wraps_in_list_order() {
        let tracks: Vec<PathBuf> = ["a", "b", "c"].iter().copied().map(track).collect();
        let mut queue = Queue::new(tracks, false, None);

        let played: Vec<PathBuf> = (0..5).map(|_| queue.next().expect("track")).collect();

        assert_eq!(
            played,
            vec![track("a"), track("b"), track("c"), track("a"), track("b")]
        );
    }

    #[test]
    fn a_reconciled_queue_continues_with_the_next_listed_track() {
        let mut queue = Queue::new(vec![track("a"), track("b"), track("c")], false, None);
        assert_eq!(queue.next(), Some(track("a")));

        queue.reconcile(vec![track("a"), track("b"), track("c"), track("d")]);

        assert_eq!(queue.next(), Some(track("b")));
        assert_eq!(queue.next(), Some(track("c")));
        assert_eq!(queue.next(), Some(track("d")));
        assert_eq!(queue.next(), Some(track("a")));
    }

    #[test]
    fn a_reconciled_queue_skips_the_removed_current_track() {
        let mut queue = Queue::new(vec![track("a"), track("b"), track("c")], false, None);
        assert_eq!(queue.next(), Some(track("a")));

        queue.reconcile(vec![track("b"), track("c")]);

        assert_eq!(queue.next(), Some(track("b")));
    }

    #[test]
    fn a_track_played_before_the_reconciliation_waits_for_the_next_round() {
        let mut queue = Queue::new(vec![track("a"), track("b")], false, None);
        assert_eq!(queue.next(), Some(track("a")));

        queue.reconcile(vec![track("a"), track("b"), track("c")]);

        assert_eq!(queue.next(), Some(track("b")));
        assert_eq!(queue.next(), Some(track("c")));
        assert_eq!(queue.next(), Some(track("a")));
    }

    #[test]
    fn a_shuffled_reconciliation_keeps_each_remaining_track_once() {
        let tracks = vec![track("a"), track("b"), track("c")];
        let mut queue = Queue::new(tracks.clone(), true, None);
        let played = queue.next().expect("first track");

        queue.reconcile(vec![track("a"), track("b"), track("c"), track("d")]);

        let mut rest: Vec<PathBuf> = (0..3).map(|_| queue.next().expect("track")).collect();
        rest.sort();
        let mut expected = tracks
            .into_iter()
            .chain(std::iter::once(track("d")))
            .filter(|path| path != &played)
            .collect::<Vec<PathBuf>>();
        expected.sort();
        assert_eq!(rest, expected);
    }

    #[test]
    fn an_empty_queue_has_no_track() {
        let mut queue = Queue::new(Vec::new(), true, None);

        assert_eq!(queue.len(), 0);
        assert_eq!(queue.next(), None);
    }

    #[test]
    fn an_empty_playlist_moves_to_the_next_one() {
        let mut rotation = Rotation::new(0);

        assert_eq!(rotation.miss(3), Some(1));
        assert_eq!(rotation.miss(3), Some(2));
        assert!(!rotation.exhausted(3));
    }

    #[test]
    fn a_full_circle_without_a_source_is_exhausted() {
        let mut rotation = Rotation::new(1);

        assert_eq!(rotation.miss(2), Some(0));
        assert_eq!(rotation.miss(2), None);
        assert!(rotation.exhausted(2));
    }

    #[test]
    fn a_wake_restarts_the_circle() {
        let mut rotation = Rotation::new(0);
        assert_eq!(rotation.miss(1), None);

        rotation.wake();

        assert!(!rotation.exhausted(1));
        assert_eq!(rotation.index(), 0);
    }
}
