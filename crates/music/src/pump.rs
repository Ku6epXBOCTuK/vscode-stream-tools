use std::collections::VecDeque;

use rubato::{FftFixedIn, Resampler};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::DecoderOptions;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::audio;
use crate::pipeline::{self, Block, Clock, Segment};

const RESAMPLE_CHUNK: usize = 4096;

pub enum Outcome {
    // NOTE: source ended (file finished / stream closed)
    Exhausted,
    // NOTE: cancelled via the token or superseded by a clock cut
    // (playlist switch, skip request)
    Interrupted,
    Failed(String),
    // NOTE: the pcm consumer is gone, so decoding cannot make progress
    Closed,
}

// NOTE: the reason sending stopped; inferring it from the clock loses "closed"
#[derive(Clone, Copy)]
enum Stop {
    Interrupted,
    Closed,
}

impl Stop {
    fn outcome(self) -> Outcome {
        match self {
            Self::Interrupted => Outcome::Interrupted,
            Self::Closed => {
                log::warn!("pump: pcm channel closed (consumer gone)");
                Outcome::Closed
            }
        }
    }
}

struct ResampleStage {
    in_rate: u32,
    frames_in: u64,
    frames_out: u64,
    resampler: Option<FftFixedIn<f32>>,
    left: VecDeque<f32>,
    right: VecDeque<f32>,
}

impl ResampleStage {
    fn new() -> Self {
        Self {
            in_rate: 0,
            frames_in: 0,
            frames_out: 0,
            resampler: None,
            left: VecDeque::new(),
            right: VecDeque::new(),
        }
    }

    fn configure(
        &mut self,
        rate: u32,
        channels: usize,
        prebuffer_blocks: usize,
    ) -> Result<(), String> {
        if rate == self.in_rate {
            return Ok(());
        }
        self.in_rate = rate;
        self.frames_in = 0;
        self.frames_out = 0;
        self.left.clear();
        self.right.clear();
        let resampling = rate != audio::TARGET_RATE;
        log::info!(
            "pump: audio spec {} Hz, {} channel(s){}, prebuffer {} blocks",
            rate,
            channels,
            if resampling {
                format!(" -> resampling to {} Hz", audio::TARGET_RATE)
            } else {
                " (no resampling)".to_string()
            },
            prebuffer_blocks
        );
        self.resampler = if resampling {
            Some(
                FftFixedIn::<f32>::new(
                    rate as usize,
                    audio::TARGET_RATE as usize,
                    RESAMPLE_CHUNK,
                    2,
                    2,
                )
                .map_err(|e| format!("resampler init failed: {e}"))?,
            )
        } else {
            None
        };
        Ok(())
    }

    fn push(&mut self, interleaved: &[f32], channels: usize) {
        self.frames_in += (interleaved.len() / channels) as u64;
        for frame in interleaved.chunks(channels) {
            let l = frame[0];
            let r = frame.get(1).copied().unwrap_or(l);
            self.left.push_back(l);
            self.right.push_back(r);
        }
    }

    fn drain(&mut self, out: &mut VecDeque<f32>) -> Result<(), String> {
        if let Some(resampler) = self.resampler.as_mut() {
            while self.left.len() >= RESAMPLE_CHUNK {
                let l: Vec<f32> = self.left.drain(..RESAMPLE_CHUNK).collect();
                let r: Vec<f32> = self.right.drain(..RESAMPLE_CHUNK).collect();
                let result = resampler
                    .process(&[l, r], None)
                    .map_err(|e| format!("resample failed: {e}"))?;
                self.frames_out += result[0].len() as u64;
                append(result, out);
            }
        } else {
            while let (Some(l), Some(r)) = (self.left.pop_front(), self.right.pop_front()) {
                out.push_back(l);
                out.push_back(r);
            }
        }
        Ok(())
    }

    fn flush(&mut self, out: &mut VecDeque<f32>) -> Result<(), String> {
        let Some(resampler) = self.resampler.as_mut() else {
            return Ok(());
        };
        let mut tail = VecDeque::new();
        if !self.left.is_empty() {
            let l: Vec<f32> = self.left.drain(..).collect();
            let r: Vec<f32> = self.right.drain(..).collect();
            let result = resampler
                .process_partial(Some(&[l, r]), None)
                .map_err(|e| format!("resample failed: {e}"))?;
            self.frames_out += result[0].len() as u64;
            append(result, &mut tail);
        }
        // NOTE: FftFixedIn keeps an overlap chunk after the last input; an empty
        // partial call pushes it out, as rubato's EOF procedure describes
        let result = resampler
            .process_partial::<Vec<f32>>(None, None)
            .map_err(|e| format!("resample failed: {e}"))?;
        self.frames_out += result[0].len() as u64;
        append(result, &mut tail);

        // NOTE: a partial call pads to a whole chunk; rubato's EOF rule keeps
        // new_length + output_delay frames, so drop the padded surplus
        let rate = self.in_rate as u64;
        let target = (self.frames_in * audio::TARGET_RATE as u64 + rate / 2) / rate
            + resampler.output_delay() as u64;
        let drop = self.frames_out.saturating_sub(target) as usize;
        for _ in 0..drop.min(tail.len() / 2) {
            tail.pop_back();
            tail.pop_back();
        }
        trim_trailing_silence(&mut tail);
        out.extend(tail);
        Ok(())
    }
}

struct Output<'a> {
    pcm: VecDeque<f32>,
    prebuffer: Vec<Block>,
    prebuffering: bool,
    prebuffer_blocks: usize,
    blocks_sent: u64,
    segment: Segment,
    started: std::time::Instant,
    blocks: &'a mpsc::Sender<Block>,
    clock: &'a Clock,
    cancel: &'a CancellationToken,
}

impl<'a> Output<'a> {
    fn new(
        blocks: &'a mpsc::Sender<Block>,
        clock: &'a Clock,
        cancel: &'a CancellationToken,
        segment: Segment,
        prebuffer_blocks: usize,
    ) -> Self {
        Self {
            pcm: VecDeque::new(),
            prebuffer: Vec::with_capacity(prebuffer_blocks),
            prebuffering: prebuffer_blocks > 0,
            prebuffer_blocks,
            blocks_sent: 0,
            segment,
            started: std::time::Instant::now(),
            blocks,
            clock,
            cancel,
        }
    }

    fn send(&mut self, block: Block) -> Result<(), Stop> {
        send_block(self.blocks, block, self.clock, self.cancel)?;
        self.blocks_sent += 1;
        if self.blocks_sent.is_multiple_of(1000) {
            log::debug!(
                "pump: {} blocks sent ({:.1}s of audio)",
                self.blocks_sent,
                self.started.elapsed().as_secs_f64()
            );
        }
        Ok(())
    }

    fn buffered(&mut self, block: Block) -> Result<(), Stop> {
        if !self.prebuffering {
            return self.send(block);
        }
        self.prebuffer.push(block);
        if self.prebuffer.len() >= self.prebuffer_blocks {
            log::debug!(
                "pump: prebuffer filled ({} blocks), starting output",
                self.prebuffer_blocks
            );
            self.release_prebuffer()?;
            self.prebuffering = false;
        }
        Ok(())
    }

    fn release_prebuffer(&mut self) -> Result<(), Stop> {
        for buffered in std::mem::take(&mut self.prebuffer) {
            self.send(buffered)?;
        }
        Ok(())
    }

    fn emit_ready(&mut self) -> Result<(), Stop> {
        while self.pcm.len() >= pipeline::BLOCK_SIZE * 2 {
            let samples: Vec<f32> = self.pcm.drain(..pipeline::BLOCK_SIZE * 2).collect();
            self.buffered(Block {
                segment: self.segment,
                samples,
            })?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), Stop> {
        self.emit_ready()?;
        if self.prebuffering {
            self.release_prebuffer()?;
            self.prebuffering = false;
        }
        if !self.pcm.is_empty() {
            let tail: Vec<f32> = self.pcm.drain(..).collect();
            let block = pipeline::padded_block(self.segment, &tail);
            self.send(block)?;
        }
        Ok(())
    }
}

fn append(result: Vec<Vec<f32>>, out: &mut VecDeque<f32>) {
    for (l, r) in result[0].iter().zip(&result[1]) {
        out.push_back(*l);
        out.push_back(*r);
    }
}

fn trim_trailing_silence(out: &mut VecDeque<f32>) {
    while out.len() >= 2 && out.back() == Some(&0.0) && out[out.len() - 2] == 0.0 {
        out.pop_back();
        out.pop_back();
    }
}

// NOTE: decodes any MediaSource and feeds interleaved 48 kHz stereo PCM blocks
// into the pipeline channel as they are produced. Runs in a blocking thread;
// a cut on the clock and `cancel` both stop it before the next send.
pub fn pump(
    source: Box<dyn MediaSource>,
    blocks: &mpsc::Sender<Block>,
    clock: &Clock,
    cancel: &CancellationToken,
    prebuffer_blocks: usize,
) -> Outcome {
    let segment = clock.current();
    let mut sink = Output::new(blocks, clock, cancel, segment, prebuffer_blocks);
    let mut stage = ResampleStage::new();
    let mss = MediaSourceStream::new(source, Default::default());
    let probed = match symphonia::default::get_probe().format(
        &Hint::new(),
        mss,
        &FormatOptions::default(),
        &MetadataOptions::default(),
    ) {
        Ok(p) => p,
        Err(e) => return Outcome::Failed(format!("probe failed: {e}")),
    };
    let mut format = probed.format;
    log::debug!(
        "pump: probed format (tracks in container: {})",
        format.tracks().len()
    );

    let track = match format.default_track() {
        Some(t) => t,
        None => return Outcome::Failed("no default audio track".to_string()),
    };
    let track_id = track.id;
    log::debug!(
        "pump: track {} codec {:?}, time_base {:?}, n_frames {:?}",
        track_id,
        track.codec_params.codec,
        track.codec_params.time_base,
        track.codec_params.n_frames
    );
    let mut decoder = match symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
    {
        Ok(d) => d,
        Err(e) => return Outcome::Failed(format!("codec init failed: {e}")),
    };

    loop {
        if superseded(cancel, clock, segment) {
            return Outcome::Interrupted;
        }

        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(SymphoniaError::IoError(e)) => {
                log::info!(
                    "pump: source exhausted after {} blocks ({:.1}s of audio): {e}",
                    sink.blocks_sent,
                    sink.started.elapsed().as_secs_f64()
                );
                if let Err(e) = stage.flush(&mut sink.pcm) {
                    log::error!("pump: {e}");
                    return Outcome::Failed(e);
                }
                if let Err(stop) = sink.flush() {
                    return stop.outcome();
                }
                return ended(cancel, clock, segment);
            }
            Err(e) => {
                log::error!("pump: demux failed: {e}");
                return Outcome::Failed(format!("demux failed: {e}"));
            }
        };
        if packet.track_id() != track_id {
            continue;
        }

        let decoded = match decoder.decode(&packet) {
            Ok(d) => d,
            Err(SymphoniaError::DecodeError(e)) => {
                log::warn!("pump: skipping corrupted packet: {e}");
                continue;
            }
            Err(SymphoniaError::IoError(e)) => {
                log::warn!("pump: io error while decoding, skipping packet: {e}");
                continue;
            }
            Err(e) => {
                log::error!("pump: decode failed: {e}");
                return Outcome::Failed(format!("decode failed: {e}"));
            }
        };

        let spec = *decoded.spec();
        if let Err(e) = stage.configure(spec.rate, spec.channels.count(), prebuffer_blocks) {
            log::error!("pump: {e}");
            return Outcome::Failed(e);
        }

        let channels = spec.channels.count().max(1);
        let mut buf = SampleBuffer::<f32>::new(decoded.capacity() as u64, spec);
        buf.copy_interleaved_ref(decoded);
        stage.push(buf.samples(), channels);

        if let Err(e) = stage.drain(&mut sink.pcm) {
            log::error!("pump: {e}");
            return Outcome::Failed(e);
        }
        if let Err(stop) = sink.emit_ready() {
            return stop.outcome();
        }
    }
}

fn superseded(cancel: &CancellationToken, clock: &Clock, segment: Segment) -> bool {
    cancel.is_cancelled() || clock.current() != segment
}

fn ended(cancel: &CancellationToken, clock: &Clock, segment: Segment) -> Outcome {
    if superseded(cancel, clock, segment) {
        Outcome::Interrupted
    } else {
        Outcome::Exhausted
    }
}

// NOTE: try_send with a wait loop so a full channel (paused playback) does not
// block cancellation forever; a cut releases the producer without the token
fn send_block(
    blocks: &mpsc::Sender<Block>,
    mut block: Block,
    clock: &Clock,
    cancel: &CancellationToken,
) -> Result<(), Stop> {
    loop {
        if superseded(cancel, clock, block.segment) {
            return Err(Stop::Interrupted);
        }
        match blocks.try_send(block) {
            Ok(()) => return Ok(()),
            Err(mpsc::error::TrySendError::Full(b)) => {
                block = b;
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(mpsc::error::TrySendError::Closed(_)) => return Err(Stop::Closed),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    fn pump_wav(bytes: Vec<u8>, prebuffer_blocks: usize) -> (Outcome, Vec<Block>) {
        let (tx, mut rx) = pipeline::channel();
        let outcome = pump(
            Box::new(Cursor::new(bytes)),
            &tx,
            &Clock::default(),
            &CancellationToken::new(),
            prebuffer_blocks,
        );
        let mut blocks = Vec::new();
        while let Ok(block) = rx.try_recv() {
            blocks.push(block);
        }
        (outcome, blocks)
    }

    fn short_tone(frames: u32, rate: u32) -> Vec<u8> {
        crate::audio::wav_bytes_with(frames, rate, |frame| {
            if frame % 2 == 0 {
                i16::MAX / 2
            } else {
                -(i16::MAX / 2)
            }
        })
    }

    #[test]
    fn a_short_track_sends_its_tail_as_one_block() {
        let (outcome, blocks) = pump_wav(short_tone(2048, audio::TARGET_RATE), 0);
        assert!(matches!(outcome, Outcome::Exhausted));
        assert_eq!(blocks.len(), 1);
        let samples = &blocks[0].samples;
        assert_eq!(samples.len(), pipeline::BLOCK_SIZE * 2);
        assert!(samples[..4096].iter().all(|sample| sample.abs() > 0.4));
        assert_eq!(samples[0], samples[1]);
        assert_eq!(samples[2], -samples[0]);
        assert!(samples[4096..].iter().all(|sample| *sample == 0.0));
    }

    #[test]
    fn a_short_resampled_track_sends_its_queued_tail() {
        let (outcome, blocks) = pump_wav(short_tone(1800, 44100), 0);
        assert!(matches!(outcome, Outcome::Exhausted));
        assert_eq!(blocks.len(), 1);
        assert!(blocks[0].samples.iter().any(|sample| sample.abs() > 0.1));
    }

    #[test]
    fn exhaustion_releases_a_partial_prebuffer() {
        let (outcome, blocks) = pump_wav(short_tone(2048, audio::TARGET_RATE), 4);
        assert!(matches!(outcome, Outcome::Exhausted));
        assert_eq!(blocks.len(), 1);
    }
}
