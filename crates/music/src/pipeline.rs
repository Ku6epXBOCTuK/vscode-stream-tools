use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::sync::mpsc;

use crate::audio;

pub const BLOCK_SIZE: usize = 4096;
// NOTE: hand-off between the decoder and the encoder, ~0.34 s; a superseded
// block is dropped, never played, so this does not add to the skip tail
pub const QUEUE_BLOCKS: usize = 4;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Segment(u64);

// NOTE: a hard cut (skip, playlist switch) opens a new segment; every hand-off
// compares against current() so a superseded source is never heard
#[derive(Clone, Default)]
pub struct Clock(Arc<AtomicU64>);

impl Clock {
    pub fn current(&self) -> Segment {
        Segment(self.0.load(Ordering::Acquire))
    }

    pub fn cut(&self) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }
}

pub struct Block {
    pub segment: Segment,
    pub samples: Vec<f32>,
}

pub fn channel() -> (mpsc::Sender<Block>, mpsc::Receiver<Block>) {
    mpsc::channel(QUEUE_BLOCKS)
}

pub fn block_duration() -> Duration {
    Duration::from_secs_f64(BLOCK_SIZE as f64 / audio::TARGET_RATE as f64)
}

pub fn silence() -> Vec<f32> {
    vec![0.0; BLOCK_SIZE * 2]
}

// NOTE: the FLAC encoder declares a fixed block size, so the last partial block
// is zero-padded; a block still belongs to exactly one segment
pub fn padded_block(segment: Segment, tail: &[f32]) -> Block {
    let mut samples = vec![0.0; BLOCK_SIZE * 2];
    let n = tail.len().min(samples.len());
    samples[..n].copy_from_slice(&tail[..n]);
    Block { segment, samples }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cut_moves_the_clock_forward() {
        let clock = Clock::default();
        let first = clock.current();
        clock.cut();
        let second = clock.current();
        clock.cut();
        assert_ne!(first, second);
        assert_ne!(second, clock.current());
    }

    #[test]
    fn clones_see_the_same_segment() {
        let clock = Clock::default();
        let encoder_side = clock.clone();
        let before = encoder_side.current();
        clock.cut();
        assert_ne!(encoder_side.current(), before);
        assert_eq!(encoder_side.current(), clock.current());
    }

    #[test]
    fn silence_is_one_stereo_block() {
        assert_eq!(silence().len(), BLOCK_SIZE * 2);
    }

    #[test]
    fn padded_block_keeps_the_tail_and_the_fixed_size() {
        let block = padded_block(Segment(7), &[1.0, -1.0, 0.5]);
        assert_eq!(block.samples.len(), BLOCK_SIZE * 2);
        assert_eq!(&block.samples[..3], &[1.0, -1.0, 0.5]);
        assert!(block.samples[3..].iter().all(|sample| *sample == 0.0));
    }
}
