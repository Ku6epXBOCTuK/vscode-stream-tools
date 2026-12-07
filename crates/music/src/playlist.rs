use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::nonpoison::{Mutex, RwLock};

use serde::{Deserialize, Serialize};

use crate::audio;
use crate::config::{KIND_LOCAL_FOLDER, KIND_NETWORK_RADIO, Playlist};

const CACHE_VERSION: u32 = 1;

#[derive(Clone)]
pub struct Cache {
    inner: Arc<Inner>,
}

struct Inner {
    file: Option<PathBuf>,
    entries: RwLock<BTreeMap<PathBuf, Vec<PathBuf>>>,
    write: Mutex<()>,
}

#[derive(Serialize, Deserialize)]
struct CacheFile {
    version: u32,
    #[serde(default)]
    entries: Vec<Entry>,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    folder: PathBuf,
    tracks: Vec<PathBuf>,
}

impl Cache {
    pub fn memory() -> Self {
        Self {
            inner: Arc::new(Inner {
                file: None,
                entries: RwLock::new(BTreeMap::new()),
                write: Mutex::new(()),
            }),
        }
    }

    pub fn open(file: PathBuf) -> Self {
        let entries = load(&file);
        Self {
            inner: Arc::new(Inner {
                file: Some(file),
                entries: RwLock::new(entries),
                write: Mutex::new(()),
            }),
        }
    }

    pub async fn queue(&self, playlist: &Playlist) -> Result<Vec<PathBuf>, String> {
        let playlist = playlist.clone();
        self.run(move |cache| cache.tracks(&playlist)).await?
    }

    pub async fn refresh(&self, playlist: &Playlist) -> Result<Vec<PathBuf>, String> {
        let playlist = playlist.clone();
        self.run(move |cache| cache.rebuild(&playlist)).await?
    }

    pub async fn forget(&self, playlist: &Playlist, track: &Path) -> Result<(), String> {
        let playlist = playlist.clone();
        let track = track.to_path_buf();
        self.run(move |cache| cache.drop_track(&playlist, &track))
            .await?
    }

    pub async fn prune(&self, playlists: &[Playlist]) {
        let playlists = playlists.to_vec();
        let result = self.run(move |cache| cache.retain(&playlists)).await;
        if let Err(e) = result {
            log::warn!("cannot prune the playlist cache: {e}");
        }
    }

    pub fn retain(&self, playlists: &[Playlist]) {
        let folders: BTreeSet<PathBuf> = playlists
            .iter()
            .filter(|playlist| playlist.kind == KIND_LOCAL_FOLDER)
            .map(|playlist| folder_key(&playlist.path))
            .collect();
        let changed = {
            let mut entries = self.inner.entries.write();
            let before = entries.len();
            entries.retain(|folder, _| folders.contains(folder));
            entries.len() != before
        };
        if changed {
            self.persist();
        }
    }

    fn tracks(&self, playlist: &Playlist) -> Result<Vec<PathBuf>, String> {
        match playlist.kind.as_str() {
            KIND_LOCAL_FOLDER => {
                let folder = folder_key(&playlist.path);
                if let Some(tracks) = self.inner.entries.read().get(&folder) {
                    return Ok(tracks.clone());
                }
                let tracks = scan(playlist)?;
                self.inner.entries.write().insert(folder, tracks.clone());
                self.persist();
                Ok(tracks)
            }
            KIND_NETWORK_RADIO => Ok(Vec::new()),
            other => Err(format!("unknown playlist type: {other}")),
        }
    }

    fn drop_track(&self, playlist: &Playlist, track: &Path) -> Result<(), String> {
        let folder = folder_key(&playlist.path);
        let changed = {
            let mut entries = self.inner.entries.write();
            let Some(tracks) = entries.get_mut(&folder) else {
                return Ok(());
            };
            let before = tracks.len();
            tracks.retain(|path| path != track);
            tracks.len() != before
        };
        // NOTE: an empty entry stays so a repeat visit does not rescan the folder
        if changed {
            self.persist();
        }
        Ok(())
    }

    fn rebuild(&self, playlist: &Playlist) -> Result<Vec<PathBuf>, String> {
        match playlist.kind.as_str() {
            KIND_LOCAL_FOLDER => {
                let tracks = scan(playlist)?;
                self.inner
                    .entries
                    .write()
                    .insert(folder_key(&playlist.path), tracks.clone());
                self.persist();
                Ok(tracks)
            }
            KIND_NETWORK_RADIO => Ok(Vec::new()),
            other => Err(format!("unknown playlist type: {other}")),
        }
    }

    async fn run<T>(&self, task: impl FnOnce(Self) -> T + Send + 'static) -> Result<T, String>
    where
        T: Send + 'static,
    {
        let cache = self.clone();
        tokio::task::spawn_blocking(move || task(cache))
            .await
            .map_err(|e| format!("playlist cache task failed: {e}"))
    }

    fn persist(&self) {
        let Some(file) = self.inner.file.as_deref() else {
            return;
        };
        // NOTE: the write mutex is taken before the entries read, and every
        // mutation drops the map guard before persisting, so the order never inverts
        let _writing = self.inner.write.lock();
        let snapshot = self.inner.entries.read().clone();
        let contents = CacheFile {
            version: CACHE_VERSION,
            entries: snapshot
                .into_iter()
                .map(|(folder, tracks)| Entry { folder, tracks })
                .collect(),
        };
        let text = match serde_json::to_string_pretty(&contents) {
            Ok(text) => text,
            Err(e) => {
                log::warn!("cannot serialize the playlist cache: {e}");
                return;
            }
        };
        if let Err(e) = write_atomic(file, &text) {
            log::warn!("cannot write the playlist cache {}: {e}", file.display());
        }
    }
}

fn load(file: &Path) -> BTreeMap<PathBuf, Vec<PathBuf>> {
    let text = match std::fs::read_to_string(file) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return BTreeMap::new(),
        Err(e) => {
            log::warn!("cannot read the playlist cache {}: {e}", file.display());
            return BTreeMap::new();
        }
    };
    let parsed: CacheFile = match serde_json::from_str(&text) {
        Ok(parsed) => parsed,
        Err(e) => {
            log::warn!(
                "the playlist cache {} is invalid ({e}), rebuilding",
                file.display()
            );
            return BTreeMap::new();
        }
    };
    if parsed.version != CACHE_VERSION {
        log::warn!(
            "the playlist cache {} has version {}, supported {CACHE_VERSION}, rebuilding",
            file.display(),
            parsed.version
        );
        return BTreeMap::new();
    }
    parsed
        .entries
        .into_iter()
        .filter(|entry| !entry.tracks.is_empty())
        .map(|entry| (entry.folder, entry.tracks))
        .collect()
}

fn folder_key(path: impl AsRef<Path>) -> PathBuf {
    let path = path.as_ref();
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

fn scan(playlist: &Playlist) -> Result<Vec<PathBuf>, String> {
    let folder = folder_key(&playlist.path);
    let tracks =
        audio::scan_folder(&folder).map_err(|e| format!("cannot scan '{}': {e}", playlist.path))?;
    if tracks.is_empty() {
        return Err(format!("folder has no audio files: {}", playlist.path));
    }
    Ok(tracks)
}

fn write_atomic(target: &Path, contents: &str) -> std::io::Result<()> {
    use std::io::Write;

    let mut name = target
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(".tmp");
    let tmp = target.with_file_name(name);
    {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(contents.as_bytes())?;
    }
    match std::fs::rename(&tmp, target) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("stream-tools-playlist-{}", fastrand::u64(..)));
            std::fs::create_dir_all(&path).expect("temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn folder(&self, name: &str, files: &[&str]) -> PathBuf {
            let folder = self.0.join(name);
            std::fs::create_dir_all(&folder).expect("folder");
            for file in files {
                std::fs::write(folder.join(file), b"").expect("audio file");
            }
            folder
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn local(path: &Path) -> Playlist {
        Playlist {
            name: "lib".to_string(),
            kind: KIND_LOCAL_FOLDER.to_string(),
            path: path.display().to_string(),
        }
    }

    #[test]
    fn first_use_scans_and_writes_the_cache_file() {
        let dir = TempDir::new();
        let folder = dir.folder("music", &["a.mp3", "b.flac"]);
        let cache_path = dir.path().join("playlist-cache.json");
        let cache = Cache::open(cache_path.clone());

        let tracks = cache.tracks(&local(&folder)).expect("tracks");

        assert_eq!(tracks.len(), 2);
        let text = std::fs::read_to_string(&cache_path).expect("cache file");
        let value: serde_json::Value = serde_json::from_str(&text).expect("json");
        assert_eq!(value["version"], CACHE_VERSION);
        assert_eq!(value["entries"].as_array().expect("entries").len(), 1);
        assert_eq!(
            value["entries"][0]["tracks"]
                .as_array()
                .expect("tracks")
                .len(),
            2
        );
    }

    #[test]
    fn a_second_run_reads_the_cache_without_the_folder() {
        let dir = TempDir::new();
        let folder = dir.folder("music", &["a.mp3", "b.flac"]);
        let cache_path = dir.path().join("playlist-cache.json");
        Cache::open(cache_path.clone())
            .tracks(&local(&folder))
            .expect("first run");

        std::fs::remove_dir_all(&folder).expect("remove folder");
        let tracks = Cache::open(cache_path)
            .tracks(&local(&folder))
            .expect("cached tracks");

        assert_eq!(tracks.len(), 2);
    }

    #[test]
    fn a_corrupted_cache_is_rebuilt() {
        let dir = TempDir::new();
        let folder = dir.folder("music", &["a.mp3"]);
        let cache_path = dir.path().join("playlist-cache.json");
        std::fs::write(&cache_path, "{not json").expect("corrupted cache");

        let tracks = Cache::open(cache_path.clone())
            .tracks(&local(&folder))
            .expect("tracks");

        assert_eq!(tracks.len(), 1);
        let text = std::fs::read_to_string(&cache_path).expect("cache file");
        assert!(serde_json::from_str::<serde_json::Value>(&text).is_ok());
    }

    #[test]
    fn a_changed_folder_rebuilds_the_cache() {
        let dir = TempDir::new();
        let first = dir.folder("first", &["a.mp3"]);
        let second = dir.folder("second", &["b.mp3", "c.mp3"]);
        let cache = Cache::open(dir.path().join("playlist-cache.json"));

        cache.tracks(&local(&first)).expect("first folder");
        let tracks = cache.tracks(&local(&second)).expect("second folder");

        assert_eq!(tracks.len(), 2);
    }

    #[test]
    fn an_unwritable_cache_still_serves_from_memory() {
        let dir = TempDir::new();
        let folder = dir.folder("music", &["a.mp3"]);
        let cache_path = dir.path().join("missing/playlist-cache.json");
        let cache = Cache::open(cache_path.clone());

        let tracks = cache.tracks(&local(&folder)).expect("tracks");

        assert_eq!(tracks.len(), 1);
        assert!(!cache_path.exists());
    }

    #[tokio::test]
    async fn refresh_picks_up_new_files() {
        let dir = TempDir::new();
        let folder = dir.folder("music", &["a.mp3"]);
        let cache_path = dir.path().join("playlist-cache.json");
        let cache = Cache::open(cache_path.clone());
        let playlist = local(&folder);

        cache.queue(&playlist).await.expect("first queue");
        std::fs::write(folder.join("b.mp3"), b"").expect("new file");
        let tracks = cache.refresh(&playlist).await.expect("refreshed tracks");

        assert_eq!(tracks.len(), 2);
        let cached = Cache::open(cache_path)
            .tracks(&playlist)
            .expect("cached tracks");
        assert_eq!(cached.len(), 2);
    }

    #[tokio::test]
    async fn a_failed_refresh_keeps_the_cached_tracks() {
        let dir = TempDir::new();
        let folder = dir.folder("music", &["a.mp3", "b.flac"]);
        let cache = Cache::open(dir.path().join("playlist-cache.json"));
        let playlist = local(&folder);
        cache.queue(&playlist).await.expect("first queue");

        std::fs::remove_dir_all(&folder).expect("remove folder");

        assert!(cache.refresh(&playlist).await.is_err());
        assert_eq!(
            cache.queue(&playlist).await.expect("cached tracks").len(),
            2
        );
    }

    #[tokio::test]
    async fn forget_removes_a_track_from_memory_and_the_cache_file() {
        let dir = TempDir::new();
        let folder = dir.folder("music", &["a.mp3", "b.flac"]);
        let cache_path = dir.path().join("playlist-cache.json");
        let cache = Cache::open(cache_path.clone());
        let playlist = local(&folder);
        let tracks = cache.queue(&playlist).await.expect("first queue");
        let removed = tracks[0].clone();

        cache.forget(&playlist, &removed).await.expect("forget");

        let remaining = cache.queue(&playlist).await.expect("cached tracks");
        assert!(!remaining.contains(&removed));
        let name = removed.file_name().expect("file name").to_string_lossy();
        let text = std::fs::read_to_string(&cache_path).expect("cache file");
        assert!(!text.contains(name.as_ref()));
    }

    #[tokio::test]
    async fn forgetting_an_unknown_playlist_is_a_noop() {
        let dir = TempDir::new();
        let folder = dir.folder("music", &["a.mp3"]);
        let cache = Cache::open(dir.path().join("playlist-cache.json"));
        let playlist = local(&folder);
        cache.queue(&playlist).await.expect("first queue");

        cache
            .forget(&playlist, &folder.join("missing.mp3"))
            .await
            .expect("forget");

        assert_eq!(cache.queue(&playlist).await.expect("tracks").len(), 1);
    }

    #[test]
    fn retain_drops_folders_that_left_the_config() {
        let dir = TempDir::new();
        let kept = dir.folder("kept", &["a.mp3"]);
        let dropped = dir.folder("dropped", &["b.mp3"]);
        let cache_path = dir.path().join("playlist-cache.json");
        let cache = Cache::open(cache_path.clone());
        cache.tracks(&local(&kept)).expect("kept");
        cache.tracks(&local(&dropped)).expect("dropped");

        cache.retain(&[local(&kept)]);

        let reopened = Cache::open(cache_path);
        assert_eq!(reopened.tracks(&local(&kept)).expect("kept").len(), 1);
        assert!(
            reopened
                .inner
                .entries
                .read()
                .get(&folder_key(&dropped))
                .is_none()
        );
    }

    #[test]
    fn a_radio_playlist_has_an_empty_queue() {
        let dir = TempDir::new();
        let cache_path = dir.path().join("playlist-cache.json");
        let cache = Cache::open(cache_path.clone());
        let radio = Playlist {
            name: "radio".to_string(),
            kind: KIND_NETWORK_RADIO.to_string(),
            path: "http://example.com/stream".to_string(),
        };

        assert!(cache.tracks(&radio).expect("radio").is_empty());
        assert!(!cache_path.exists());
    }
}
