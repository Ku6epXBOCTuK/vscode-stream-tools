use std::collections::VecDeque;
use std::error::Error;
use std::sync::Arc;
use std::sync::nonpoison::RwLock;

use bytes::Bytes;
use flacenc::bitsink::ByteSink;
use flacenc::component::{BitRepr, Stream};
use flacenc::config::Encoder as EncoderConfig;
use flacenc::encode_fixed_size_frame;
use flacenc::error::Verify;
use flacenc::source::{Fill, FrameBuf};
use tokio::sync::{broadcast, mpsc};

use crate::audio;
use crate::pipeline::{self, Block, Clock, Segment};
use crate::player::{self, Status};

// NOTE: bounded playback-ahead for a slow subscriber; a client that falls
// further behind skips chunks instead of replaying seconds of history
const BROADCAST_CAPACITY: usize = 16;
// NOTE: burst-on-connect is ~0.5 s: clients are local, so a small burst keeps
// track changes responsive
const RECENT_CAPACITY: usize = 6;

#[derive(Clone)]
pub struct Chunk {
    pub segment: Segment,
    pub bytes: Bytes,
}

pub struct SharedAudio {
    pub tx: broadcast::Sender<Chunk>,
    pub header: Bytes,
    pub recent: Arc<RwLock<VecDeque<Chunk>>>,
    pub clock: Clock,
}

enum Tick {
    Live(Block),
    Superseded,
    Starved,
}

// NOTE: segment is compared per block, never once per iteration: a cut that
// lands mid-iteration must not reject the blocks of the segment it opened
fn next_block(rx: &mut mpsc::Receiver<Block>, clock: &Clock) -> Tick {
    let mut superseded = false;
    while let Ok(block) = rx.try_recv() {
        if block.segment == clock.current() {
            return Tick::Live(block);
        }
        superseded = true;
    }
    if superseded {
        Tick::Superseded
    } else {
        Tick::Starved
    }
}

pub fn start_encoder(
    mut pcm_rx: mpsc::Receiver<Block>,
    player: player::Shared,
    clock: Clock,
) -> Result<SharedAudio, Box<dyn Error>> {
    let encoder_config = EncoderConfig::default()
        .into_verified()
        .map_err(|(_, e)| format!("invalid FLAC encoder config: {e}"))?;

    let mut stream = Stream::new(audio::TARGET_RATE as usize, 2, 16)
        .map_err(|e| format!("failed to create FLAC stream: {e}"))?;
    stream
        .stream_info_mut()
        .set_block_sizes(pipeline::BLOCK_SIZE, pipeline::BLOCK_SIZE)
        .map_err(|e| format!("invalid FLAC block size: {e}"))?;
    stream
        .stream_info_mut()
        .set_frame_sizes(0, 0)
        .map_err(|e| format!("invalid FLAC frame size: {e}"))?;
    let stream_info = stream.stream_info().clone();

    let mut header_sink = ByteSink::new();
    stream
        .write(&mut header_sink)
        .map_err(|e| format!("FLAC header write failed: {e}"))?;
    let header = Bytes::copy_from_slice(header_sink.as_slice());

    let (tx, _) = broadcast::channel::<Chunk>(BROADCAST_CAPACITY);
    let recent: Arc<RwLock<VecDeque<Chunk>>> = Arc::new(RwLock::new(VecDeque::new()));

    let producer_tx = tx.clone();
    let producer_recent = recent.clone();
    let producer_clock = clock.clone();
    tokio::spawn(async move {
        let block_duration = pipeline::block_duration();
        let mut next_deadline = tokio::time::Instant::now();
        let mut frame_number: usize = 0;
        let mut underruns: u64 = 0;
        let mut framebuf = match FrameBuf::with_size(2, pipeline::BLOCK_SIZE) {
            Ok(fb) => fb,
            Err(e) => {
                log::error!("failed to allocate FLAC frame buffer: {e}");
                return;
            }
        };
        log::info!(
            "encoder loop started (block {} frames, {} ms per frame)",
            pipeline::BLOCK_SIZE,
            block_duration.as_millis()
        );

        loop {
            let (playing, volume) = {
                let s = player.read();
                (matches!(s.status, Status::Playing), s.volume)
            };

            let (samples, segment) = if playing {
                match next_block(&mut pcm_rx, &producer_clock) {
                    Tick::Live(block) => {
                        if underruns > 0 {
                            log::info!("pcm recovered after {underruns} starved blocks");
                            underruns = 0;
                        }
                        (block.samples, block.segment)
                    }
                    Tick::Superseded => (pipeline::silence(), producer_clock.current()),
                    Tick::Starved => {
                        underruns += 1;
                        if underruns == 1 || underruns.is_multiple_of(500) {
                            log::warn!("pcm underrun: encoder starved ({underruns} blocks)");
                        }
                        (pipeline::silence(), producer_clock.current())
                    }
                }
            } else {
                // NOTE: the queue keeps its blocks while paused, so resume replays at most
                // QUEUE_BLOCKS; cutting a segment here would reject the live pump's blocks
                (pipeline::silence(), producer_clock.current())
            };

            let mut ints = Vec::with_capacity(pipeline::BLOCK_SIZE * 2);
            for s in samples {
                ints.push((s.clamp(-1.0, 1.0) * volume * i16::MAX as f32) as i32);
            }

            if let Err(e) = framebuf.fill_interleaved(&ints) {
                log::error!("failed to fill FLAC frame buffer: {e}");
                return;
            }

            let frame = match encode_fixed_size_frame(
                &encoder_config,
                &framebuf,
                frame_number,
                &stream_info,
            ) {
                Ok(frame) => frame,
                Err(e) => {
                    log::error!("FLAC frame encode failed: {e}");
                    frame_number += 1;
                    continue;
                }
            };
            frame_number = (frame_number + 1) % (1usize << 31);

            let mut sink = ByteSink::new();
            if let Err(e) = frame.write(&mut sink) {
                log::error!("FLAC frame write failed: {e}");
                continue;
            }
            let chunk = Chunk {
                segment,
                bytes: Bytes::copy_from_slice(sink.as_slice()),
            };

            let _ = producer_tx.send(chunk.clone());
            if producer_tx.receiver_count() > 0 && frame_number.is_multiple_of(1000) {
                log::debug!(
                    "frame {frame_number} broadcast to {} subscriber(s)",
                    producer_tx.receiver_count()
                );
            }
            {
                let mut queue = producer_recent.write();
                queue.push_back(chunk);
                while queue.len() > RECENT_CAPACITY {
                    queue.pop_front();
                }
            }

            next_deadline += block_duration;
            tokio::time::sleep_until(next_deadline).await;
        }
    });

    Ok(SharedAudio {
        tx,
        header,
        recent,
        clock,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline;

    fn block(segment: Segment, sample: f32) -> Block {
        Block {
            segment,
            samples: vec![sample; 2],
        }
    }

    #[test]
    fn next_block_skips_superseded_segments() {
        let (tx, mut rx) = pipeline::channel();
        let clock = Clock::default();
        let old = clock.current();
        tx.try_send(block(old, 1.0)).expect("stale block");
        clock.cut();
        let live = clock.current();
        tx.try_send(block(live, 2.0)).expect("live block");

        match next_block(&mut rx, &clock) {
            Tick::Live(delivered) => assert_eq!(delivered.samples, vec![2.0; 2]),
            _ => panic!("a live block must be delivered"),
        }
        assert!(matches!(next_block(&mut rx, &clock), Tick::Starved));
    }

    #[test]
    fn next_block_reports_superseded_when_only_stale_blocks_remain() {
        let (tx, mut rx) = pipeline::channel();
        let clock = Clock::default();
        tx.try_send(block(clock.current(), 1.0))
            .expect("stale block");
        clock.cut();
        assert!(matches!(next_block(&mut rx, &clock), Tick::Superseded));
    }

    #[test]
    fn next_block_reports_a_starve_on_an_empty_queue() {
        let (_tx, mut rx) = pipeline::channel();
        let clock = Clock::default();
        assert!(matches!(next_block(&mut rx, &clock), Tick::Starved));
    }
}
