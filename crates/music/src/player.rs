use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::nonpoison::{Mutex, RwLock};

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::config::Playlist;
use crate::pipeline::{self, Clock};
use crate::{audio, pump, radio};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Status {
    Playing,
    Paused,
    Stopped,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Playing => "playing",
            Status::Paused => "paused",
            Status::Stopped => "stopped",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    NextPlaylist,
    PrevPlaylist,
    NextTrack,
    ToggleShuffle,
    SwitchTo(usize),
}

impl Command {
    fn label(&self) -> String {
        match self {
            Command::NextPlaylist => "next playlist".to_string(),
            Command::PrevPlaylist => "previous playlist".to_string(),
            Command::NextTrack => "next track".to_string(),
            Command::ToggleShuffle => "shuffle".to_string(),
            Command::SwitchTo(index) => format!("playlist {index}"),
        }
    }
}

// NOTE: the supervisor resolves a command into an intent, so the player
// reacts wherever it is parked instead of only between tracks
#[derive(Clone, Copy, Debug)]
enum Intent {
    NextPlaylist,
    PrevPlaylist,
    SkipTrack,
    SwitchTo(usize),
}

pub struct PlayerState {
    pub status: Status,
    pub volume: f32,
    pub current_track: Option<String>,
    pub playlist_index: usize,
}

pub type Shared = Arc<RwLock<PlayerState>>;
pub type SharedPlaylists = Arc<RwLock<Vec<Playlist>>>;
pub type SharedShuffle = Arc<AtomicBool>;

// NOTE: handles for the player task, bundled so its entry point stays small
struct Ctx {
    state: Shared,
    playlists: SharedPlaylists,
    shuffle: SharedShuffle,
    clock: Clock,
    cancel: Arc<Mutex<CancellationToken>>,
    pcm_tx: mpsc::Sender<pipeline::Block>,
    on_track_change: crate::api::TrackChangeHook,
}

fn build_queue(playlist: &Playlist) -> Result<Vec<PathBuf>, String> {
    log::debug!(
        "building queue for playlist '{}' ({}): {}",
        playlist.name,
        playlist.kind,
        playlist.path
    );
    match playlist.kind.as_str() {
        "local_folder" => {
            let files = audio::scan_folder(std::path::Path::new(&playlist.path))
                .map_err(|e| format!("cannot scan '{}': {e}", playlist.path))?;
            if files.is_empty() {
                Err(format!("folder has no audio files: {}", playlist.path))
            } else {
                log::info!("queue for '{}': {} tracks", playlist.name, files.len());
                Ok(files)
            }
        }
        "network_radio" => Ok(Vec::new()),
        other => Err(format!("unknown playlist type: {other}")),
    }
}

fn resolve(
    intent: Intent,
    count: usize,
    pl_idx: usize,
    switch: &mut Option<usize>,
    skip: &mut bool,
) {
    if count == 0 {
        log::error!("ignoring a command: no playlists configured");
        return;
    }
    match intent {
        Intent::NextPlaylist => *switch = Some((switch.unwrap_or(pl_idx) + 1) % count),
        Intent::PrevPlaylist => *switch = Some((switch.unwrap_or(pl_idx) + count - 1) % count),
        Intent::SkipTrack => *skip = true,
        Intent::SwitchTo(index) => {
            if index < count {
                *switch = Some(index);
            } else {
                log::error!("ignoring a switch to playlist index {index}: only {count} configured");
            }
        }
    }
}

fn cancel_current(slot: &Mutex<CancellationToken>) {
    slot.lock().cancel();
}

fn on_radio(playlists: &SharedPlaylists, state: &Shared) -> bool {
    let index = state.read().playlist_index;
    playlists
        .read()
        .get(index)
        .map(|p| p.kind == "network_radio")
        .unwrap_or(false)
}

pub struct PlayerSetup {
    pub playlists: SharedPlaylists,
    pub start_index: usize,
    pub queue: Vec<PathBuf>,
    pub volume: f32,
    pub shuffle: SharedShuffle,
    pub pcm_tx: mpsc::Sender<pipeline::Block>,
    pub clock: Clock,
    pub on_track_change: crate::api::TrackChangeHook,
}

pub fn spawn(setup: PlayerSetup) -> (Shared, mpsc::Sender<Command>) {
    let PlayerSetup {
        playlists,
        start_index,
        queue,
        volume,
        shuffle,
        pcm_tx,
        clock,
        on_track_change,
    } = setup;
    let state = Arc::new(RwLock::new(PlayerState {
        status: Status::Playing,
        volume,
        current_track: None,
        playlist_index: start_index,
    }));
    let (cmd_tx, cmd_rx) = mpsc::channel::<Command>(32);
    let (intent_tx, intent_rx) = mpsc::unbounded_channel::<Intent>();
    let ctx = Ctx {
        state: state.clone(),
        playlists: playlists.clone(),
        shuffle,
        clock,
        cancel: Arc::new(Mutex::new(CancellationToken::new())),
        pcm_tx,
        on_track_change,
    };

    tokio::spawn(supervise(
        cmd_rx,
        intent_tx,
        state.clone(),
        playlists.clone(),
        ctx.shuffle.clone(),
        ctx.clock.clone(),
        ctx.cancel.clone(),
    ));

    log::info!(
        "player task started: start index {}, queue {} tracks, volume {:.2}",
        start_index,
        queue.len(),
        volume
    );
    tokio::spawn(play(intent_rx, ctx, queue, start_index));

    (state, cmd_tx)
}

// NOTE: owns the command channel: every command becomes an intent plus a
// cancellation of the live source, so a press never waits for the player
// task to reach a checkpoint
async fn supervise(
    mut cmd_rx: mpsc::Receiver<Command>,
    intents: mpsc::UnboundedSender<Intent>,
    state: Shared,
    playlists: SharedPlaylists,
    shuffle_flag: SharedShuffle,
    clock: Clock,
    cancel_slot: Arc<Mutex<CancellationToken>>,
) {
    while let Some(cmd) = cmd_rx.recv().await {
        match cmd {
            Command::ToggleShuffle => {
                let now = !shuffle_flag.load(Ordering::Relaxed);
                shuffle_flag.store(now, Ordering::Relaxed);
                log::info!(
                    "shuffle turned {}: the current source keeps playing, the new order applies from the next track",
                    if now { "on" } else { "off" }
                );
            }
            Command::NextTrack => {
                if on_radio(&playlists, &state) {
                    log::debug!(
                        "command {}: next track has no effect on a live stream",
                        cmd.label()
                    );
                    continue;
                }
                log::info!("command {}: skipping the current track", cmd.label());
                let _ = intents.send(Intent::SkipTrack);
                clock.cut();
                cancel_current(&cancel_slot);
            }
            Command::NextPlaylist | Command::PrevPlaylist => {
                let intent = if matches!(cmd, Command::NextPlaylist) {
                    Intent::NextPlaylist
                } else {
                    Intent::PrevPlaylist
                };
                log::info!("command {}: playlist switch requested", cmd.label());
                let _ = intents.send(intent);
                clock.cut();
                cancel_current(&cancel_slot);
            }
            Command::SwitchTo(index) => {
                log::info!("command {}: playlist switch requested", cmd.label());
                let _ = intents.send(Intent::SwitchTo(index));
                clock.cut();
                cancel_current(&cancel_slot);
            }
        }
    }

    // NOTE: the player exits when the intent channel closes, so break out of
    // the live source first
    cancel_current(&cancel_slot);
    log::warn!("player command channel closed, stopping the current source");
}

fn track_duration(path: &std::path::Path) -> Option<std::time::Duration> {
    let file = std::fs::File::open(path).ok()?;
    let mss = symphonia::core::io::MediaSourceStream::new(Box::new(file), Default::default());
    let probed = symphonia::default::get_probe()
        .format(
            &Default::default(),
            mss,
            &Default::default(),
            &Default::default(),
        )
        .ok()?;
    let track = probed.format.default_track()?;
    let params = &track.codec_params;
    let n_frames = params.n_frames?;
    let sample_rate = params.sample_rate?;
    if sample_rate == 0 {
        return None;
    }
    Some(std::time::Duration::from_secs_f64(
        n_frames as f64 / sample_rate as f64,
    ))
}

fn format_track_message(identity: &str, duration: Option<std::time::Duration>) -> String {
    let time = chrono::Local::now().format("%H:%M");
    match duration {
        Some(duration) => {
            let total = duration.as_secs();
            let minutes = total / 60;
            let seconds = total % 60;
            format!("🎵 {time} {identity} ({minutes}:{seconds:02})")
        }
        None => format!("🎵 {time} {identity}"),
    }
}

fn notify_track_change(
    on_track_change: &crate::api::TrackChangeHook,
    last_notified: &mut Option<String>,
    identity: &str,
    duration: Option<std::time::Duration>,
) {
    let identity = identity.trim();
    if identity.is_empty() {
        return;
    }
    if last_notified.as_deref() == Some(identity) {
        return;
    }
    *last_notified = Some(identity.to_string());
    (on_track_change)(format_track_message(identity, duration));
}

async fn play(
    mut intents: mpsc::UnboundedReceiver<Intent>,
    ctx: Ctx,
    mut queue: Vec<PathBuf>,
    mut pl_idx: usize,
) {
    let mut order: Vec<usize> = (0..queue.len()).collect();
    let mut pos = 0usize;
    let mut switch: Option<usize> = None;
    let mut shuffle = ctx.shuffle.load(Ordering::Relaxed);
    if shuffle {
        fastrand::shuffle(&mut order);
    }
    log::info!(
        "player queue ready: {} tracks, shuffle {}",
        order.len(),
        shuffle
    );
    let mut last_notified: Option<String> = None;

    loop {
        // NOTE: a fresh token per iteration, installed before the intents are
        // drained, closes the window where a command could land between them
        let token = CancellationToken::new();
        *ctx.cancel.lock() = token.clone();

        // NOTE: snapshot: additions via POST /api/playlists apply on the next iteration
        let playlists = ctx.playlists.read().clone();
        let count = playlists.len();
        // NOTE: the API keeps the index right when a playlist is removed
        if count > 0 {
            pl_idx = ctx.state.read().playlist_index.min(count - 1);
        }

        let mut skip = false;
        let mut quit = false;
        loop {
            match intents.try_recv() {
                Ok(intent) => resolve(intent, count, pl_idx, &mut switch, &mut skip),
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    quit = true;
                    break;
                }
            }
        }
        if quit {
            log::warn!("player command channel closed, player task exiting");
            return;
        }
        if skip {
            pos += 1;
            log::debug!(
                "queue position advanced to {} of {} on a skip request",
                pos % order.len().max(1) + 1,
                order.len()
            );
        }

        if let Some(new_idx) = switch.take() {
            log::info!("switching to playlist index {new_idx}");
            match playlists.get(new_idx).map(build_queue) {
                Some(Ok(q)) => {
                    queue = q;
                    pl_idx = new_idx;
                    pos = 0;
                    order = (0..queue.len()).collect();
                    if shuffle {
                        fastrand::shuffle(&mut order);
                    }
                    {
                        let mut s = ctx.state.write();
                        s.playlist_index = pl_idx;
                    }
                    log::info!(
                        "switched playlist: '{}' (index {}, {} tracks)",
                        playlists[pl_idx].name,
                        pl_idx,
                        queue.len()
                    );
                }
                Some(Err(e)) => {
                    let current = playlists
                        .get(pl_idx)
                        .map(|p| p.name.as_str())
                        .unwrap_or("unknown");
                    log::error!(
                        "cannot switch to playlist index {new_idx} ('{}'): {e}; keeping playlist '{current}'",
                        playlists[new_idx].name
                    );
                }
                None => log::error!(
                    "playlist index {new_idx} no longer exists ({} configured), staying on index {pl_idx}",
                    playlists.len()
                ),
            }
        }

        let flag = ctx.shuffle.load(Ordering::Relaxed);
        if flag != shuffle {
            shuffle = flag;
            let current = order.get(pos % order.len().max(1)).copied().unwrap_or(0);
            order = (0..queue.len()).collect();
            if shuffle {
                fastrand::shuffle(&mut order);
            }
            pos = order.iter().position(|&i| i == current).unwrap_or(0);
            log::info!(
                "shuffle {} from outside the player, keeping the current track and applying the new order",
                if shuffle { "enabled" } else { "disabled" }
            );
        }

        if let Some(pl) = playlists.get(pl_idx)
            && pl.kind == "network_radio"
        {
            {
                let mut s = ctx.state.write();
                s.current_track = Some(pl.name.clone());
            }
            notify_track_change(&ctx.on_track_change, &mut last_notified, &pl.name, None);
            log::info!("now playing: radio '{}' -> {}", pl.name, pl.path);
            match radio::run(&pl.path, &ctx.pcm_tx, &ctx.clock, &token).await {
                radio::Outcome::Interrupted => {
                    log::info!("radio stopped on request (playlist index {pl_idx})");
                    continue;
                }
                radio::Outcome::GaveUp => {
                    if count > 1 {
                        let next = (pl_idx + 1) % count;
                        log::warn!(
                            "radio gave up on '{}', moving to playlist index {next}",
                            pl.name
                        );
                        switch = Some(next);
                    } else {
                        log::warn!("radio gave up on '{}', the only playlist left", pl.name);
                    }
                    continue;
                }
                radio::Outcome::Closed => {
                    log::warn!("radio pipeline closed, player task exiting");
                    return;
                }
            }
        }

        if queue.is_empty() {
            log::debug!(
                "queue empty on playlist index {pl_idx}, waiting for playlists to be added"
            );
            tokio::select! {
                _ = token.cancelled() => {}
                _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => {}
            }
            continue;
        }

        let queue_pos = order.get(pos % order.len()).copied().unwrap_or(0);
        let path = queue[queue_pos].clone();
        let name = path
            .file_stem()
            .or_else(|| path.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        let probe_path = path.clone();
        let duration = match tokio::task::spawn_blocking(move || track_duration(&probe_path)).await
        {
            Ok(duration) => duration,
            Err(e) => {
                log::warn!("track duration lookup failed for '{name}': {e}");
                None
            }
        };
        {
            let mut s = ctx.state.write();
            s.current_track = Some(name.clone());
        }
        notify_track_change(&ctx.on_track_change, &mut last_notified, &name, duration);
        log::info!(
            "now playing: {name} (track {}/{})",
            pos % order.len() + 1,
            order.len()
        );
        log::debug!("  file: {}", path.display());

        let file = match std::fs::File::open(&path) {
            Ok(f) => f,
            Err(e) => {
                log::error!(
                    "failed to open '{}': {e}, skipping to next track",
                    path.display()
                );
                pos += 1;
                continue;
            }
        };
        log::debug!(
            "  opened {} ({} bytes)",
            path.display(),
            file.metadata().map(|m| m.len()).unwrap_or(0)
        );

        let pump_tx = ctx.pcm_tx.clone();
        let pump_clock = ctx.clock.clone();
        let pump_cancel = token.clone();
        let mut handle = tokio::task::spawn_blocking(move || {
            pump::pump(Box::new(file), &pump_tx, &pump_clock, &pump_cancel, 0)
        });

        let playlist_name = playlists
            .get(pl_idx)
            .map(|p| p.name.as_str())
            .unwrap_or("unknown");
        let mut advance = false;
        tokio::select! {
            _ = token.cancelled() => {
                let _ = handle.await;
                log::info!("track interrupted: {name} (playlist '{playlist_name}')");
            }
            result = &mut handle => {
                match result {
                    Ok(pump::Outcome::Exhausted) => {
                        log::info!("track finished: {name} (playlist '{playlist_name}')");
                        advance = true;
                    }
                    Ok(pump::Outcome::Interrupted) => {
                        log::info!("track interrupted: {name} (playlist '{playlist_name}')");
                    }
                    Ok(pump::Outcome::Failed(e)) => {
                        log::error!(
                            "playback of '{name}' failed: {e} | file: {} | playlist '{playlist_name}' (index {pl_idx})",
                            path.display()
                        );
                        advance = true;
                    }
                    Err(e) => {
                        log::error!(
                            "pump task panicked for '{name}' (file: {}): {e}",
                            path.display()
                        );
                        advance = true;
                    }
                }
            }
        }

        if advance && switch.is_none() {
            pos += 1;
            if shuffle && order.len() > 1 && pos.is_multiple_of(order.len()) {
                fastrand::shuffle(&mut order);
                log::debug!("shuffle: new random round of {} tracks", order.len());
            }
            log::debug!(
                "queue position advanced to {} of {}",
                pos % order.len().max(1) + 1,
                order.len()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn notify_track_change_skips_empty_and_duplicates() {
        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        let hook: crate::api::TrackChangeHook = Arc::new(move |track| {
            sink.lock().expect("lock").push(track);
        });
        let mut last = None;

        notify_track_change(&hook, &mut last, "", None);
        notify_track_change(&hook, &mut last, "  ", None);
        notify_track_change(&hook, &mut last, "Artist - Title", None);
        notify_track_change(&hook, &mut last, "Artist - Title", None);
        notify_track_change(&hook, &mut last, " Artist - Title ", None);
        notify_track_change(
            &hook,
            &mut last,
            "Artist - Title 2",
            Some(std::time::Duration::from_secs(222)),
        );

        let seen = seen.lock().expect("lock");
        assert_eq!(seen.len(), 2);
        assert!(seen[0].starts_with("🎵 "));
        assert!(seen[0].contains("Artist - Title"));
        assert!(!seen[0].contains("(3:42)"));
        assert!(seen[1].starts_with("🎵 "));
        assert!(seen[1].contains("Artist - Title 2"));
        assert!(seen[1].ends_with("(3:42)"));
    }
}
