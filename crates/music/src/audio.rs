use std::path::{Path, PathBuf};

pub const TARGET_RATE: u32 = 48000;

const AUDIO_EXTENSIONS: [&str; 6] = ["mp3", "flac", "wav", "aac", "m4a", "ogg"];

#[cfg(test)]
pub fn wav_bytes(frames: u32) -> Vec<u8> {
    wav_bytes_with(frames, TARGET_RATE, |_| 0)
}

#[cfg(test)]
pub fn wav_bytes_with(frames: u32, rate: u32, sample: impl Fn(u32) -> i16) -> Vec<u8> {
    let data_len = frames * 2;
    let mut bytes = Vec::with_capacity(44 + data_len as usize);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&rate.to_le_bytes());
    bytes.extend_from_slice(&(rate * 2).to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_len.to_le_bytes());
    for frame in 0..frames {
        bytes.extend_from_slice(&sample(frame).to_le_bytes());
    }
    bytes
}

pub fn scan_folder(dir: &Path) -> Result<Vec<PathBuf>, Box<dyn std::error::Error + Send + Sync>> {
    fn visit(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                visit(&path, out)?;
            } else if path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| AUDIO_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
                .unwrap_or(false)
            {
                out.push(path);
            }
        }
        Ok(())
    }

    let mut files = Vec::new();
    let started = std::time::Instant::now();
    match visit(dir, &mut files) {
        Ok(()) => {}
        Err(e) => {
            log::error!("failed to scan {}: {e}", dir.display());
            return Err(Box::new(e));
        }
    }
    files.sort();
    log::info!(
        "scanned {}: {} audio files in {:.1}s",
        dir.display(),
        files.len(),
        started.elapsed().as_secs_f64()
    );
    Ok(files)
}
