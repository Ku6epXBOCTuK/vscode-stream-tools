use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::nonpoison::RwLock;

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use serde::Deserialize;
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::config::{KIND_LOCAL_FOLDER, KIND_NETWORK_RADIO, MusicConfig, Playlist};
use crate::pipeline;
use crate::player;
use crate::playlist;
use crate::streamer;

pub type ChangeHook = Arc<dyn Fn(MusicConfig) + Send + Sync>;
pub type TrackChangeHook = Arc<dyn Fn(String) + Send + Sync>;

struct ApiError(StatusCode, String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let ApiError(status, message) = self;
        (status, Json(serde_json::json!({ "error": message }))).into_response()
    }
}

pub struct MusicState {
    audio: Arc<streamer::SharedAudio>,
    player: player::Shared,
    playlists: player::SharedPlaylists,
    shuffle: player::SharedShuffle,
    cmd_tx: mpsc::Sender<player::CommandEnvelope>,
    cache: playlist::Cache,
    on_change: ChangeHook,
}

impl MusicState {
    pub fn snapshot(&self) -> MusicConfig {
        let (volume, index) = {
            let s = self.player.read();
            (s.volume, s.playlist_index)
        };
        MusicConfig {
            volume,
            shuffle: self.shuffle.load(Ordering::Relaxed),
            current_playlist_index: index,
            playlists: self.playlists.read().clone(),
        }
    }

    fn persist(&self) {
        (self.on_change)(self.snapshot());
    }

    async fn command(&self, cmd: player::Command, action: &str) -> StatusCode {
        let (ack_tx, ack_rx) = oneshot::channel();
        let envelope = player::CommandEnvelope {
            command: cmd,
            ack: Some(ack_tx),
        };
        if let Err(e) = self.cmd_tx.try_send(envelope) {
            log::error!("failed to queue {action}: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR;
        }
        if ack_rx.await.is_err() {
            log::error!("player stopped before it could acknowledge {action}");
            return StatusCode::INTERNAL_SERVER_ERROR;
        }
        log::info!("control: {action}");
        StatusCode::OK
    }

    fn sources_changed(&self) {
        let envelope = player::CommandEnvelope::new(player::Command::SourcesChanged);
        if let Err(e) = self.cmd_tx.try_send(envelope) {
            log::error!("failed to report the changed playlist sources: {e}");
        }
    }

    pub fn current_track(&self) -> Option<String> {
        let state = self.player.read();
        if state.status == player::Status::Stopped {
            return None;
        }
        state
            .current_track
            .clone()
            .filter(|track| !track.trim().is_empty())
    }
}

pub struct Music {
    state: Arc<MusicState>,
}

impl Music {
    pub fn start(
        config: MusicConfig,
        cache: playlist::Cache,
        on_change: ChangeHook,
        on_track_change: TrackChangeHook,
    ) -> Result<Self, String> {
        let (pcm_tx, pcm_rx) = pipeline::channel();
        let clock = pipeline::Clock::default();
        cache.retain(&config.playlists);
        let playlists: player::SharedPlaylists = Arc::new(RwLock::new(config.playlists.clone()));
        let shuffle: player::SharedShuffle =
            Arc::new(std::sync::atomic::AtomicBool::new(config.shuffle));
        let (player_state, cmd_tx) = player::spawn(player::PlayerSetup {
            playlists: playlists.clone(),
            start_index: config.current_playlist_index,
            volume: config.volume,
            shuffle: shuffle.clone(),
            pcm_tx,
            clock: clock.clone(),
            cache: cache.clone(),
            on_track_change,
        });
        let audio = streamer::start_encoder(pcm_rx, player_state.clone(), clock)
            .map_err(|e| format!("failed to start audio broadcast: {e}"))?;

        Ok(Self {
            state: Arc::new(MusicState {
                audio: Arc::new(audio),
                player: player_state,
                playlists,
                shuffle,
                cmd_tx,
                cache,
                on_change,
            }),
        })
    }

    pub fn state(&self) -> Arc<MusicState> {
        self.state.clone()
    }

    pub fn snapshot(&self) -> MusicConfig {
        self.state.snapshot()
    }
}

pub fn router(state: Arc<MusicState>) -> Router {
    Router::new()
        .route("/music/control", post(control_handler))
        .route("/music/volume", post(volume_handler))
        .route("/music/now_playing", get(now_playing_handler))
        .route(
            "/music/playlists",
            get(list_playlists_handler).post(add_playlist_handler),
        )
        .route(
            "/music/playlists/{index}",
            patch(update_playlist_handler).delete(delete_playlist_handler),
        )
        .route(
            "/music/playlists/{index}/refresh",
            post(refresh_playlist_handler),
        )
        .route("/music/stream", get(stream_handler))
        .with_state(state)
}

async fn stream_handler(State(state): State<Arc<MusicState>>) -> Response {
    log::info!(
        "stream client connected (total subscribers: {})",
        state.audio.tx.receiver_count()
    );
    let clock = state.audio.clock.clone();
    let (mut rx, snapshot) = {
        let recent = state.audio.recent.read();
        let rx = state.audio.tx.subscribe();
        let snapshot: Vec<streamer::Chunk> = recent.iter().cloned().collect();
        (rx, snapshot)
    };
    let header_bytes = state.audio.header.clone();

    let body = async_stream::stream! {
        yield Ok::<bytes::Bytes, std::io::Error>(header_bytes);
        for chunk in snapshot {
            if chunk.segment == clock.current() {
                yield Ok(chunk.bytes);
            }
        }
        loop {
            match rx.recv().await {
                Ok(chunk) => {
                    if chunk.segment == clock.current() {
                        yield Ok(chunk.bytes);
                    }
                }
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    log::warn!("stream client lagged by {n} chunks");
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
        log::info!("stream client disconnected");
    };

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "audio/flac")
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::CONNECTION, "keep-alive")
        .body(Body::from_stream(body))
        .expect("failed to build stream response")
}

#[derive(Deserialize)]
struct ControlRequest {
    action: String,
}

async fn control_handler(
    State(state): State<Arc<MusicState>>,
    Json(req): Json<ControlRequest>,
) -> StatusCode {
    match req.action.as_str() {
        "play" | "pause" | "stop" => {
            let cmd = match req.action.as_str() {
                "play" => player::Command::Play,
                "pause" => player::Command::Pause,
                _ => player::Command::Stop,
            };
            state.command(cmd, &req.action).await
        }
        "next_playlist" | "prev_playlist" | "next_track" | "toggle_shuffle" => {
            let cmd = match req.action.as_str() {
                "next_playlist" => player::Command::NextPlaylist,
                "prev_playlist" => player::Command::PrevPlaylist,
                "next_track" => player::Command::NextTrack,
                _ => player::Command::ToggleShuffle,
            };
            state.command(cmd, &req.action).await
        }
        other => {
            log::warn!("control: unknown action '{other}'");
            StatusCode::BAD_REQUEST
        }
    }
}

#[derive(Deserialize)]
struct VolumeRequest {
    volume: f32,
}

async fn volume_handler(
    State(state): State<Arc<MusicState>>,
    Json(req): Json<VolumeRequest>,
) -> StatusCode {
    if !(0.0..=1.0).contains(&req.volume) {
        log::warn!("volume rejected: {} is out of range", req.volume);
        return StatusCode::BAD_REQUEST;
    }
    state.player.write().volume = req.volume;
    state.persist();
    log::info!("volume: {:.2}", req.volume);
    StatusCode::OK
}

async fn now_playing_handler(State(state): State<Arc<MusicState>>) -> Json<serde_json::Value> {
    let (status, track, volume, index) = {
        let s = state.player.read();
        (
            s.status,
            s.current_track.clone(),
            s.volume,
            s.playlist_index,
        )
    };
    let (playlist, playlist_type) = {
        let playlists = state.playlists.read();
        match playlists.get(index) {
            Some(pl) => (Some(pl.name.clone()), Some(pl.kind.clone())),
            None => (None, None),
        }
    };
    Json(serde_json::json!({
        "status": status.as_str(),
        "track": track,
        "volume": volume,
        "playlist_index": index,
        "playlist": playlist,
        "playlist_type": playlist_type,
        "shuffle": state.shuffle.load(Ordering::Relaxed),
    }))
}

async fn list_playlists_handler(State(state): State<Arc<MusicState>>) -> Json<serde_json::Value> {
    let playlists = state.playlists.read();
    let current = state.player.read().playlist_index;
    Json(serde_json::json!({
        "current": current,
        "playlists": *playlists,
    }))
}

#[derive(Deserialize)]
struct AddPlaylistRequest {
    name: String,
    #[serde(rename = "type")]
    kind: String,
    path: String,
}

async fn validate_playlist(cache: &playlist::Cache, playlist: &Playlist) -> Result<(), String> {
    match playlist.kind.as_str() {
        KIND_LOCAL_FOLDER => cache.refresh(playlist).await.map(|_| ()),
        KIND_NETWORK_RADIO => {
            if playlist.path.starts_with("http://") || playlist.path.starts_with("https://") {
                Ok(())
            } else {
                Err(format!("'{}' is not an http(s) URL", playlist.path))
            }
        }
        other => Err(format!("unknown type '{other}'")),
    }
}

async fn add_playlist_handler(
    State(state): State<Arc<MusicState>>,
    Json(req): Json<AddPlaylistRequest>,
) -> StatusCode {
    let name = req.name.trim().to_string();
    let path = req.path.trim().to_string();
    if name.is_empty() || path.is_empty() {
        log::warn!("add playlist rejected: empty name or path");
        return StatusCode::BAD_REQUEST;
    }

    let playlist = Playlist {
        name: name.clone(),
        kind: req.kind,
        path,
    };
    if let Err(e) = validate_playlist(&state.cache, &playlist).await {
        log::warn!("add playlist rejected: {e}");
        return StatusCode::BAD_REQUEST;
    }

    {
        let mut playlists = state.playlists.write();
        playlists.push(playlist);
        log::info!(
            "added playlist '{}' at index {} (total playlists: {})",
            name,
            playlists.len() - 1,
            playlists.len()
        );
    }
    state.persist();
    state.sources_changed();
    StatusCode::OK
}

async fn refresh_playlist_handler(
    State(state): State<Arc<MusicState>>,
    Path(index): Path<usize>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let playlist = {
        let playlists = state.playlists.read();
        playlists.get(index).cloned().ok_or_else(|| {
            ApiError(
                StatusCode::NOT_FOUND,
                format!("playlist index {index} does not exist"),
            )
        })?
    };
    if playlist.kind != KIND_LOCAL_FOLDER {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            format!("'{}' is not a local folder playlist", playlist.name),
        ));
    }

    let tracks = state.cache.refresh(&playlist).await.map_err(|e| {
        log::warn!("refresh of playlist index {index} failed: {e}");
        ApiError(StatusCode::BAD_REQUEST, e)
    })?;

    state
        .cmd_tx
        .try_send(player::CommandEnvelope::new(player::Command::Refresh(
            index,
        )))
        .map_err(|e| {
            log::error!("failed to queue the refresh of playlist index {index}: {e}");
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "the player did not accept the refresh".to_string(),
            )
        })?;

    log::info!(
        "refreshed playlist index {index} ('{}'): {} tracks",
        playlist.name,
        tracks.len()
    );
    Ok(Json(serde_json::json!({ "tracks": tracks.len() })))
}

#[derive(Deserialize)]
struct UpdatePlaylistRequest {
    name: Option<String>,
    path: Option<String>,
}

async fn update_playlist_handler(
    State(state): State<Arc<MusicState>>,
    Path(index): Path<usize>,
    Json(req): Json<UpdatePlaylistRequest>,
) -> StatusCode {
    let (current, name, path) = {
        let playlists = state.playlists.read();
        let Some(playlist) = playlists.get(index).cloned() else {
            log::warn!("update playlist rejected: index {index} does not exist");
            return StatusCode::NOT_FOUND;
        };
        let name = match req.name.as_deref() {
            Some(raw) => raw.trim().to_string(),
            None => playlist.name.clone(),
        };
        let path = match req.path.as_deref() {
            Some(raw) => raw.trim().to_string(),
            None => playlist.path.clone(),
        };
        (playlist, name, path)
    };
    if name.is_empty() || path.is_empty() {
        log::warn!("update playlist rejected: empty name or path");
        return StatusCode::BAD_REQUEST;
    }

    let path_changed = path != current.path;
    let updated = Playlist {
        name,
        kind: current.kind.clone(),
        path,
    };
    if path_changed && let Err(e) = validate_playlist(&state.cache, &updated).await {
        log::warn!("update playlist rejected: {e}");
        return StatusCode::BAD_REQUEST;
    }

    {
        let mut playlists = state.playlists.write();
        let Some(slot) = playlists.get_mut(index) else {
            log::warn!("update playlist rejected: index {index} no longer exists");
            return StatusCode::NOT_FOUND;
        };
        *slot = updated.clone();
    }
    if path_changed {
        let playlists = state.playlists.read().clone();
        state.cache.prune(&playlists).await;
    }

    let active = state.player.read().playlist_index;
    if path_changed
        && index == active
        && state
            .cmd_tx
            .try_send(player::CommandEnvelope::new(player::Command::SwitchTo(
                index,
            )))
            .is_err()
    {
        log::error!("failed to queue the reload of playlist index {index}");
    }
    log::info!(
        "updated playlist index {index} ('{}'): {}",
        updated.name,
        updated.path
    );
    state.persist();
    state.sources_changed();
    StatusCode::OK
}

async fn delete_playlist_handler(
    State(state): State<Arc<MusicState>>,
    Path(index): Path<usize>,
) -> StatusCode {
    let removed = {
        let mut playlists = state.playlists.write();
        if index >= playlists.len() {
            log::warn!("delete playlist rejected: index {index} does not exist");
            return StatusCode::NOT_FOUND;
        }
        if playlists.len() == 1 {
            log::warn!("delete playlist rejected: at least one playlist must remain");
            return StatusCode::CONFLICT;
        }
        playlists.remove(index)
    };
    let remaining_playlists = state.playlists.read().clone();
    let remaining = remaining_playlists.len();
    state.cache.prune(&remaining_playlists).await;

    let current = state.player.read().playlist_index;
    if index < current {
        state.player.write().playlist_index = current - 1;
    } else if index == current {
        let next = index.min(remaining - 1);
        state.player.write().playlist_index = next;
        if state
            .cmd_tx
            .try_send(player::CommandEnvelope::new(player::Command::SwitchTo(
                next,
            )))
            .is_err()
        {
            log::error!("failed to queue the switch to playlist index {next}");
        }
    }
    log::info!("removed playlist '{}' at index {index}", removed.name);
    state.persist();
    StatusCode::OK
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use http_body_util::BodyExt;
    use std::sync::nonpoison::Mutex;
    use std::time::Duration;
    use tower::ServiceExt;

    fn start(config: MusicConfig) -> (Music, Arc<Mutex<Vec<MusicConfig>>>) {
        start_with(config, crate::playlist::Cache::memory())
    }

    fn start_with(
        config: MusicConfig,
        cache: crate::playlist::Cache,
    ) -> (Music, Arc<Mutex<Vec<MusicConfig>>>) {
        let saved = Arc::new(Mutex::new(Vec::new()));
        let sink = saved.clone();
        let music = Music::start(
            config,
            cache,
            Arc::new(move |config| sink.lock().push(config)),
            Arc::new(|_| {}),
        )
        .expect("music must start");
        (music, saved)
    }

    async fn body_json(response: Response) -> serde_json::Value {
        let body = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        serde_json::from_slice(&body).expect("json")
    }

    fn refresh_request(index: usize) -> axum::http::Request<Body> {
        axum::http::Request::builder()
            .method("POST")
            .uri(format!("/music/playlists/{index}/refresh"))
            .body(Body::empty())
            .expect("request")
    }

    fn json_request(method: &str, uri: &str, body: &str) -> axum::http::Request<Body> {
        axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .expect("request")
    }

    #[tokio::test]
    async fn volume_update_is_saved_and_reported() {
        let (music, saved) = start(MusicConfig::default());
        let router = router(music.state());

        let response = router
            .clone()
            .oneshot(json_request("POST", "/music/volume", r#"{"volume":0.35}"#))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);

        let response = router
            .oneshot(
                axum::http::Request::builder()
                    .uri("/music/now_playing")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        let value = body_json(response).await;
        assert!((value["volume"].as_f64().expect("volume") - 0.35).abs() < 1e-6);

        let saved = saved.lock();
        assert_eq!(saved.last().expect("saved config").volume, 0.35);
    }

    #[tokio::test]
    async fn stream_serves_a_flac_header() {
        let (music, _saved) = start(MusicConfig::default());
        let response = router(music.state())
            .oneshot(
                axum::http::Request::builder()
                    .uri("/music/stream")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "audio/flac");

        let body = response.into_body();
        let mut frames = body.into_data_stream();
        let frame = tokio::time::timeout(Duration::from_secs(2), frames.next())
            .await
            .expect("a frame must arrive")
            .expect("stream must have a frame")
            .expect("data frame");
        assert!(frame.starts_with(b"fLaC"));
    }

    #[tokio::test]
    async fn unknown_playlist_kind_is_rejected() {
        let (music, _saved) = start(MusicConfig::default());
        let response = router(music.state())
            .oneshot(json_request(
                "POST",
                "/music/playlists",
                r#"{"name":"x","type":"weird","path":"http://example.com"}"#,
            ))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn deleting_the_last_playlist_is_rejected() {
        let config = MusicConfig {
            playlists: vec![Playlist {
                name: "a".to_string(),
                kind: KIND_NETWORK_RADIO.to_string(),
                path: "http://example.com/stream".to_string(),
            }],
            ..MusicConfig::default()
        };
        let (music, _saved) = start(config);
        let response = router(music.state())
            .oneshot(
                axum::http::Request::builder()
                    .method("DELETE")
                    .uri("/music/playlists/0")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn adding_a_local_playlist_writes_the_cache_file() {
        let dir = std::env::temp_dir().join(format!("stream-tools-api-{}", fastrand::u64(..)));
        let folder = dir.join("music");
        std::fs::create_dir_all(&folder).expect("folder");
        std::fs::write(folder.join("a.mp3"), b"").expect("audio file");
        let cache_path = dir.join("playlist-cache.json");

        let saved = Arc::new(Mutex::new(Vec::new()));
        let sink = saved.clone();
        let music = Music::start(
            MusicConfig::default(),
            crate::playlist::Cache::open(cache_path.clone()),
            Arc::new(move |config| sink.lock().push(config)),
            Arc::new(|_| {}),
        )
        .expect("music must start");

        let body = serde_json::json!({
            "name": "lib",
            "type": KIND_LOCAL_FOLDER,
            "path": folder.display().to_string(),
        })
        .to_string();
        let response = router(music.state())
            .oneshot(json_request("POST", "/music/playlists", &body))
            .await
            .expect("response");

        assert_eq!(response.status(), StatusCode::OK);
        let text = std::fs::read_to_string(&cache_path).expect("cache file");
        let value: serde_json::Value = serde_json::from_str(&text).expect("json");
        let tracks = value["entries"][0]["tracks"].as_array().expect("tracks");
        assert_eq!(tracks.len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn refreshing_a_local_playlist_reports_the_track_count() {
        let dir = std::env::temp_dir().join(format!("stream-tools-api-{}", fastrand::u64(..)));
        let folder = dir.join("music");
        std::fs::create_dir_all(&folder).expect("folder");
        std::fs::write(folder.join("a.wav"), crate::audio::wav_bytes(4096)).expect("audio file");
        let cache_path = dir.join("playlist-cache.json");
        let config = MusicConfig {
            playlists: vec![Playlist {
                name: "lib".to_string(),
                kind: KIND_LOCAL_FOLDER.to_string(),
                path: folder.display().to_string(),
            }],
            ..MusicConfig::default()
        };
        let (music, _saved) = start_with(config, crate::playlist::Cache::open(cache_path.clone()));
        let router = router(music.state());

        let response = router
            .clone()
            .oneshot(refresh_request(0))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body_json(response).await["tracks"], 1);

        std::fs::write(folder.join("b.wav"), crate::audio::wav_bytes(4096)).expect("audio file");
        let response = router.oneshot(refresh_request(0)).await.expect("response");
        assert_eq!(body_json(response).await["tracks"], 2);
        let text = std::fs::read_to_string(&cache_path).expect("cache file");
        assert!(text.contains("b.wav"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn refreshing_a_radio_playlist_is_rejected() {
        let config = MusicConfig {
            playlists: vec![Playlist {
                name: "radio".to_string(),
                kind: KIND_NETWORK_RADIO.to_string(),
                path: "http://example.com/stream".to_string(),
            }],
            ..MusicConfig::default()
        };
        let (music, _saved) = start(config);

        let response = router(music.state())
            .oneshot(refresh_request(0))
            .await
            .expect("response");

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let error = body_json(response).await["error"]
            .as_str()
            .expect("error text")
            .to_string();
        assert!(error.contains("local folder playlist"));
    }

    #[tokio::test]
    async fn control_commands_publish_the_status() {
        let dir = std::env::temp_dir().join(format!("stream-tools-control-{}", fastrand::u64(..)));
        let folder = dir.join("music");
        std::fs::create_dir_all(&folder).expect("folder");
        std::fs::write(folder.join("a.wav"), crate::audio::wav_bytes(96_000)).expect("wav");
        let config = MusicConfig {
            playlists: vec![Playlist {
                name: "music".to_string(),
                kind: KIND_LOCAL_FOLDER.to_string(),
                path: folder.display().to_string(),
            }],
            ..MusicConfig::default()
        };
        let (music, _saved) = start_with(config, crate::playlist::Cache::memory());
        let router = router(music.state());

        for (action, status) in [
            ("pause", "paused"),
            ("stop", "stopped"),
            ("play", "playing"),
        ] {
            let response = router
                .clone()
                .oneshot(json_request(
                    "POST",
                    "/music/control",
                    &format!(r#"{{"action":"{action}"}}"#),
                ))
                .await
                .expect("response");
            assert_eq!(response.status(), StatusCode::OK);

            let response = router
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .uri("/music/now_playing")
                        .body(Body::empty())
                        .expect("request"),
                )
                .await
                .expect("response");
            assert_eq!(body_json(response).await["status"], status);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn refreshing_an_unknown_playlist_is_rejected() {
        let (music, _saved) = start(MusicConfig::default());

        let response = router(music.state())
            .oneshot(refresh_request(7))
            .await
            .expect("response");

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
}
