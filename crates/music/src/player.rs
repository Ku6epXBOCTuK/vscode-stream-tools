use std::collections::HashMap;
use std::io::{Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::nonpoison::{Mutex, RwLock};
use std::time::Duration;

use symphonia::core::io::MediaSourceStream;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::config::{KIND_NETWORK_RADIO, Playlist};
use crate::pipeline::{self, Clock};
use crate::playlist::Cache;
use crate::queue::{Queue, Rotation};
use crate::{pump, radio};

const MAX_TRACK_ATTEMPTS: u8 = 3;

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
    Refresh(usize),
    Wake,
}

impl Command {
    fn label(&self) -> String {
        match self {
            Command::NextPlaylist => "next playlist".to_string(),
            Command::PrevPlaylist => "previous playlist".to_string(),
            Command::NextTrack => "next track".to_string(),
            Command::ToggleShuffle => "shuffle".to_string(),
            Command::SwitchTo(index) => format!("playlist {index}"),
            Command::Refresh(index) => format!("refresh of playlist {index}"),
            Command::Wake => "playback wake".to_string(),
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
    Refresh(usize),
    Wake,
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
    cache: Cache,
    on_track_change: crate::api::TrackChangeHook,
}

#[derive(Default)]
struct Attempts {
    failed: HashMap<PathBuf, u8>,
}

impl Attempts {
    fn record(&mut self, track: &Path) -> bool {
        let count = self.failed.entry(track.to_path_buf()).or_default();
        *count += 1;
        *count >= MAX_TRACK_ATTEMPTS
    }

    fn forget(&mut self, track: &Path) {
        self.failed.remove(track);
    }
}

struct Session {
    playlist: Playlist,
    queue: Queue,
}

impl Session {
    fn matches(&self, playlist: &Playlist) -> bool {
        self.playlist.kind == playlist.kind && self.playlist.path == playlist.path
    }

    async fn reload(&mut self, cache: &Cache) {
        match cache.queue(&self.playlist).await {
            Ok(tracks) => self.queue.reconcile(tracks),
            Err(e) => log::error!("cannot reload playlist '{}': {e}", self.playlist.name),
        }
    }
}

struct Opened {
    file: std::fs::File,
    duration: Option<Duration>,
}

// NOTE: intents are drained before the playlist snapshot, so a wake is never
// consumed against stale playlists and then parked with the new one untried
fn drain(intents: &mut mpsc::UnboundedReceiver<Intent>) -> (Vec<Intent>, bool) {
    let mut batch = Vec::new();
    loop {
        match intents.try_recv() {
            Ok(intent) => batch.push(intent),
            Err(mpsc::error::TryRecvError::Empty) => return (batch, false),
            Err(mpsc::error::TryRecvError::Disconnected) => return (batch, true),
        }
    }
}

#[derive(Default)]
struct Applied {
    switch: Option<usize>,
    reload: bool,
}

fn apply(intents: &[Intent], count: usize, pl_idx: usize, rotation: &mut Rotation) -> Applied {
    let mut applied = Applied::default();
    if count == 0 {
        return applied;
    }
    for &intent in intents {
        match intent {
            Intent::NextPlaylist => {
                applied.switch = Some((applied.switch.unwrap_or(pl_idx) + 1) % count)
            }
            Intent::PrevPlaylist => {
                applied.switch = Some((applied.switch.unwrap_or(pl_idx) + count - 1) % count)
            }
            Intent::SwitchTo(index) if index < count => applied.switch = Some(index),
            Intent::SwitchTo(index) => {
                log::error!("ignoring a switch to playlist index {index}: only {count} configured");
            }
            Intent::Refresh(index) if index == pl_idx => applied.reload = true,
            Intent::Refresh(index) => {
                log::debug!("ignoring a refresh of playlist index {index}: index {pl_idx} is live");
            }
            Intent::Wake => rotation.wake(),
            Intent::SkipTrack => {}
        }
    }
    applied
}

fn cancel_current(slot: &Mutex<CancellationToken>) {
    slot.lock().cancel();
}

fn publish_index(ctx: &Ctx, index: usize) {
    ctx.state.write().playlist_index = index;
}

fn miss(ctx: &Ctx, rotation: &mut Rotation, count: usize) {
    let from = rotation.index();
    if let Some(next) = rotation.miss(count) {
        log::info!("playlist index {from} has no playable source, moving to {next}");
        publish_index(ctx, next);
    }
}

fn open_track(path: &Path) -> Result<Opened, String> {
    let mut file = std::fs::File::open(path).map_err(|e| format!("cannot open the file: {e}"))?;
    let duration = {
        // NOTE: the clone shares the file cursor with the decoder handle
        let probe_file = file
            .try_clone()
            .map_err(|e| format!("cannot clone the file handle: {e}"))?;
        let mss = MediaSourceStream::new(Box::new(probe_file), Default::default());
        let probed = symphonia::default::get_probe()
            .format(
                &Default::default(),
                mss,
                &Default::default(),
                &Default::default(),
            )
            .map_err(|e| format!("cannot probe the format: {e}"))?;
        let track = probed
            .format
            .default_track()
            .ok_or("no default audio track")?;
        let params = &track.codec_params;
        match (params.n_frames, params.sample_rate) {
            (Some(0), _) => return Err("the track has zero length".to_string()),
            (Some(frames), Some(rate)) if rate > 0 => {
                Some(Duration::from_secs_f64(frames as f64 / rate as f64))
            }
            _ => None,
        }
    };
    // NOTE: probing advances the file cursor, the decoder starts from byte zero
    file.seek(SeekFrom::Start(0))
        .map_err(|e| format!("cannot rewind the file: {e}"))?;
    Ok(Opened { file, duration })
}

fn format_track_message(identity: &str, duration: Option<Duration>) -> String {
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
    duration: Option<Duration>,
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

async fn unplayable(
    ctx: &Ctx,
    session: &mut Session,
    attempts: &mut Attempts,
    track: &Path,
    name: &str,
) {
    if !attempts.record(track) {
        return;
    }
    log::warn!(
        "track '{name}' failed {MAX_TRACK_ATTEMPTS} times, removing it from '{}'",
        session.playlist.name
    );
    attempts.forget(track);
    session.queue.remove(track);
    if let Err(e) = ctx.cache.forget(&session.playlist, track).await {
        log::warn!("cannot remove '{name}' from the playlist cache: {e}");
    }
}

pub struct PlayerSetup {
    pub playlists: SharedPlaylists,
    pub start_index: usize,
    pub volume: f32,
    pub shuffle: SharedShuffle,
    pub pcm_tx: mpsc::Sender<pipeline::Block>,
    pub clock: Clock,
    pub cache: Cache,
    pub on_track_change: crate::api::TrackChangeHook,
}

pub fn spawn(setup: PlayerSetup) -> (Shared, mpsc::Sender<Command>) {
    let PlayerSetup {
        playlists,
        start_index,
        volume,
        shuffle,
        pcm_tx,
        clock,
        cache,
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
        cache,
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
        "player task started: start index {}, volume {:.2}",
        start_index,
        volume
    );
    tokio::spawn(play(intent_rx, ctx, start_index));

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
            Command::Wake => {
                log::debug!(
                    "command {}: resuming playback if it was parked",
                    cmd.label()
                );
                let _ = intents.send(Intent::Wake);
            }
            Command::NextTrack => {
                let index = state.read().playlist_index;
                let is_radio = playlists
                    .read()
                    .get(index)
                    .is_some_and(|p| p.kind == KIND_NETWORK_RADIO);
                if is_radio {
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
            Command::Refresh(index) => {
                log::info!(
                    "command {}: the rescanned list applies from the next track",
                    cmd.label()
                );
                let _ = intents.send(Intent::Refresh(index));
            }
        }
    }

    // NOTE: the player exits when the intent channel closes, so break out of
    // the live source first
    cancel_current(&cancel_slot);
    log::warn!("player command channel closed, stopping the current source");
}

async fn play(mut intents: mpsc::UnboundedReceiver<Intent>, ctx: Ctx, start_index: usize) {
    let mut rotation = Rotation::new(start_index);
    let mut session: Option<Session> = None;
    let mut attempts = Attempts::default();
    let mut last_played: Option<PathBuf> = None;
    let mut last_notified: Option<String> = None;

    loop {
        // NOTE: a fresh token per iteration, installed before the intents are
        // drained, closes the window where a command could land between them
        let token = CancellationToken::new();
        *ctx.cancel.lock() = token.clone();

        let (batch, quit) = drain(&mut intents);
        if quit {
            log::warn!("player command channel closed, player task exiting");
            return;
        }

        let playlists = ctx.playlists.read().clone();
        let count = playlists.len();
        rotation.set_index(ctx.state.read().playlist_index);
        rotation.clamp(count);

        let applied = apply(&batch, count, rotation.index(), &mut rotation);
        if let Some(index) = applied.switch {
            log::info!("switching to playlist index {index}");
            rotation.restart(index);
            publish_index(&ctx, index);
            session = None;
        }

        if rotation.exhausted(count) {
            {
                let mut s = ctx.state.write();
                if s.status != Status::Stopped {
                    log::warn!("no playable playlist left, playback stopped");
                }
                s.status = Status::Stopped;
                s.current_track = None;
            }
            last_notified = None;
            let Some(intent) = intents.recv().await else {
                log::warn!("player command channel closed, player task exiting");
                return;
            };
            let applied = apply(
                std::slice::from_ref(&intent),
                count,
                rotation.index(),
                &mut rotation,
            );
            if let Some(index) = applied.switch {
                rotation.restart(index);
                publish_index(&ctx, index);
                session = None;
            }
            if applied.reload {
                session = None;
            }
            rotation.wake();
            ctx.state.write().status = Status::Playing;
            log::info!("playback resumed on a command or a playlist update");
            continue;
        }

        let playlist = &playlists[rotation.index()];
        let shuffle = ctx.shuffle.load(Ordering::Relaxed);

        if playlist.kind == KIND_NETWORK_RADIO {
            session = None;
            rotation.played();
            {
                let mut s = ctx.state.write();
                s.current_track = Some(playlist.name.clone());
            }
            notify_track_change(
                &ctx.on_track_change,
                &mut last_notified,
                &playlist.name,
                None,
            );
            log::info!(
                "now playing: radio '{}' -> {}",
                playlist.name,
                playlist.path
            );
            match radio::run(&playlist.path, &ctx.pcm_tx, &ctx.clock, &token).await {
                radio::Outcome::Interrupted => {
                    log::info!(
                        "radio stopped on request (playlist index {})",
                        rotation.index()
                    );
                }
                radio::Outcome::GaveUp => {
                    log::warn!("radio gave up on '{}'", playlist.name);
                    miss(&ctx, &mut rotation, count);
                }
                radio::Outcome::Closed => {
                    log::warn!("radio pipeline closed, player task exiting");
                    return;
                }
            }
            continue;
        }

        if applied.reload {
            match session.as_mut().filter(|session| session.matches(playlist)) {
                Some(session) => session.reload(&ctx.cache).await,
                None => log::debug!(
                    "playlist '{}' is rescanned with its next load",
                    playlist.name
                ),
            }
        }

        if session.as_ref().is_none_or(|s| !s.matches(playlist)) {
            let tracks = match ctx.cache.queue(playlist).await {
                Ok(tracks) => tracks,
                Err(e) => {
                    log::error!("cannot load playlist '{}': {e}", playlist.name);
                    miss(&ctx, &mut rotation, count);
                    continue;
                }
            };
            if tracks.is_empty() {
                log::warn!("playlist '{}' has no tracks", playlist.name);
                miss(&ctx, &mut rotation, count);
                continue;
            }
            rotation.played();
            session = Some(Session {
                playlist: playlist.clone(),
                queue: Queue::new(tracks, shuffle, last_played.clone()),
            });
        }

        let current = session.as_mut().expect("a playlist session is loaded");
        current.queue.set_shuffle(shuffle);
        let Some(path) = current.queue.next() else {
            miss(&ctx, &mut rotation, count);
            continue;
        };
        last_played = Some(path.clone());
        let name = path
            .file_stem()
            .or_else(|| path.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());

        let probe_path = path.clone();
        let opened = match tokio::task::spawn_blocking(move || open_track(&probe_path)).await {
            Ok(Ok(opened)) => opened,
            Ok(Err(e)) => {
                log::error!(
                    "track '{name}' is not playable: {e} | file: {}",
                    path.display()
                );
                unplayable(&ctx, current, &mut attempts, &path, &name).await;
                continue;
            }
            Err(e) => {
                log::error!("track inspection task failed for '{name}': {e}");
                continue;
            }
        };

        {
            let mut s = ctx.state.write();
            s.current_track = Some(name.clone());
        }
        notify_track_change(
            &ctx.on_track_change,
            &mut last_notified,
            &name,
            opened.duration,
        );
        log::info!(
            "now playing: {name} (playlist '{}', {} tracks)",
            playlist.name,
            current.queue.len()
        );
        log::debug!("  file: {}", path.display());

        let pump_tx = ctx.pcm_tx.clone();
        let pump_clock = ctx.clock.clone();
        let pump_cancel = token.clone();
        let mut handle = tokio::task::spawn_blocking(move || {
            pump::pump(
                Box::new(opened.file),
                &pump_tx,
                &pump_clock,
                &pump_cancel,
                0,
            )
        });

        let playlist_name = playlist.name.clone();
        tokio::select! {
            _ = token.cancelled() => {
                let _ = handle.await;
                log::info!("track interrupted: {name} (playlist '{playlist_name}')");
            }
            result = &mut handle => {
                match result {
                    Ok(pump::Outcome::Exhausted) => {
                        log::info!("track finished: {name} (playlist '{playlist_name}')");
                    }
                    Ok(pump::Outcome::Interrupted) => {
                        log::info!("track interrupted: {name} (playlist '{playlist_name}')");
                    }
                    Ok(pump::Outcome::Failed(e)) => {
                        log::error!(
                            "playback of '{name}' failed: {e} | file: {} | playlist '{playlist_name}'",
                            path.display()
                        );
                        unplayable(&ctx, current, &mut attempts, &path, &name).await;
                    }
                    Ok(pump::Outcome::Closed) => {
                        log::warn!("pcm pipeline closed, player task exiting");
                        return;
                    }
                    Err(e) => {
                        log::error!(
                            "pump task panicked for '{name}' (file: {}): {e}",
                            path.display()
                        );
                        unplayable(&ctx, current, &mut attempts, &path, &name).await;
                    }
                }
            }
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

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("stream-tools-player-{}", fastrand::u64(..)));
            std::fs::create_dir_all(&path).expect("temp dir");
            Self(path)
        }

        fn folder(&self, name: &str) -> PathBuf {
            let folder = self.0.join(name);
            std::fs::create_dir_all(&folder).expect("folder");
            folder
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn local(name: &str, path: &Path) -> Playlist {
        Playlist {
            name: name.to_string(),
            kind: crate::config::KIND_LOCAL_FOLDER.to_string(),
            path: path.display().to_string(),
        }
    }

    fn broken_file(folder: &Path, name: &str) {
        std::fs::write(folder.join(name), b"").expect("broken audio file");
    }

    fn silent_wav(folder: &Path) {
        std::fs::write(folder.join("tone.wav"), crate::audio::wav_bytes(4096)).expect("wav file");
    }

    fn start(
        playlists: Vec<Playlist>,
        cache: Cache,
    ) -> (
        Shared,
        mpsc::Sender<Command>,
        mpsc::Receiver<pipeline::Block>,
        SharedPlaylists,
    ) {
        let (pcm_tx, pcm_rx) = pipeline::channel();
        let shared = Arc::new(RwLock::new(playlists));
        let state = spawn(PlayerSetup {
            playlists: shared.clone(),
            start_index: 0,
            volume: 1.0,
            shuffle: Arc::new(AtomicBool::new(false)),
            pcm_tx,
            clock: Clock::default(),
            cache,
            on_track_change: Arc::new(|_| {}),
        });
        (state.0, state.1, pcm_rx, shared)
    }

    fn play_in_realtime(mut rx: mpsc::Receiver<pipeline::Block>) {
        tokio::spawn(async move {
            while rx.recv().await.is_some() {
                tokio::time::sleep(pipeline::block_duration()).await;
            }
        });
    }

    async fn wait_until(state: &Shared, want: impl Fn(&PlayerState) -> bool) {
        let started = tokio::time::Instant::now();
        loop {
            if want(&state.read()) {
                return;
            }
            let state = state.read();
            assert!(
                started.elapsed() < Duration::from_secs(3),
                "the player did not reach the expected state: {:?}, {:?}, playlist {}",
                state.status,
                state.current_track,
                state.playlist_index
            );
            drop(state);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn an_empty_playlist_moves_to_the_next_one() {
        let dir = TempDir::new();
        let empty = dir.folder("empty");
        let music = dir.folder("music");
        silent_wav(&music);
        let (state, cmd, mut pcm_rx, _playlists) = start(
            vec![local("empty", &empty), local("music", &music)],
            Cache::memory(),
        );

        wait_until(&state, |s| {
            s.playlist_index == 1 && s.current_track.as_deref() == Some("tone")
        })
        .await;
        let block = tokio::time::timeout(Duration::from_secs(2), pcm_rx.recv())
            .await
            .expect("a decoded block")
            .expect("pcm sender is alive");
        assert_eq!(block.samples.len(), pipeline::BLOCK_SIZE * 2);

        drop(cmd);
    }

    #[tokio::test]
    async fn three_failures_remove_the_track_and_stop_the_player() {
        let dir = TempDir::new();
        let music = dir.folder("music");
        broken_file(&music, "broken.mp3");
        let cache_path = dir.0.join("playlist-cache.json");
        let (state, cmd, _pcm_rx, _playlists) = start(
            vec![local("music", &music)],
            Cache::open(cache_path.clone()),
        );

        wait_until(&state, |s| s.status == Status::Stopped).await;

        let track = music.join("broken.mp3").display().to_string();
        let text = std::fs::read_to_string(cache_path).expect("cache file");
        assert!(!text.contains(&track));
        assert_eq!(state.read().current_track, None);

        drop(cmd);
    }

    #[tokio::test]
    async fn pause_survives_track_changes() {
        let dir = TempDir::new();
        let music = dir.folder("music");
        silent_wav(&music);
        std::fs::copy(music.join("tone.wav"), music.join("zsecond.wav")).expect("second track");
        let (state, cmd, _pcm_rx, _playlists) =
            start(vec![local("music", &music)], Cache::memory());
        wait_until(&state, |s| s.current_track.as_deref() == Some("tone")).await;

        state.write().status = Status::Paused;
        tokio::time::sleep(Duration::from_millis(300)).await;

        assert_eq!(state.read().status, Status::Paused);
        drop(cmd);
    }

    #[tokio::test]
    async fn a_refresh_keeps_the_current_track_and_applies_after_it() {
        let dir = TempDir::new();
        let music = dir.folder("music");
        std::fs::write(music.join("a.wav"), crate::audio::wav_bytes(96_000)).expect("wav");
        let playlist = local("music", &music);
        let cache = Cache::memory();
        let (state, cmd, pcm_rx, _playlists) = start(vec![playlist.clone()], cache.clone());
        play_in_realtime(pcm_rx);
        wait_until(&state, |s| s.current_track.as_deref() == Some("a")).await;

        std::fs::write(music.join("b.wav"), crate::audio::wav_bytes(48_000)).expect("wav");
        cache.refresh(&playlist).await.expect("cache refresh");
        cmd.send(Command::Refresh(0))
            .await
            .expect("refresh command");

        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(state.read().current_track.as_deref(), Some("a"));

        wait_until(&state, |s| s.current_track.as_deref() == Some("b")).await;
        drop(cmd);
    }

    #[tokio::test]
    async fn a_playlist_added_while_stopped_restarts_playback() {
        let dir = TempDir::new();
        let broken = dir.folder("broken");
        broken_file(&broken, "broken.mp3");
        let music = dir.folder("music");
        silent_wav(&music);
        let (state, cmd, _pcm_rx, playlists) =
            start(vec![local("broken", &broken)], Cache::memory());
        wait_until(&state, |s| s.status == Status::Stopped).await;

        playlists.write().push(local("music", &music));
        cmd.send(Command::Wake).await.expect("wake");

        wait_until(&state, |s| {
            s.status == Status::Playing && s.current_track.as_deref() == Some("tone")
        })
        .await;
        drop(cmd);
    }
}
