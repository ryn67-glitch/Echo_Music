use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// `%APPDATA%\Echo\` — корень личной библиотеки.
pub fn data_dir() -> Option<PathBuf> {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from))?;
    Some(base.join("Echo"))
}

pub fn store_file() -> Option<PathBuf> {
    Some(data_dir()?.join("library.json"))
}

/// Сюда копируются треки, чтобы библиотека жила независимо от исходных файлов.
pub fn tracks_dir() -> Option<PathBuf> {
    Some(data_dir()?.join("tracks"))
}

/// Сюда копируются обложки плейлистов.
pub fn covers_dir() -> Option<PathBuf> {
    Some(data_dir()?.join("covers"))
}

/// Временный спул для HLS-сегментов: живёт только на время воспроизведения.
pub fn hls_dir() -> Option<PathBuf> {
    static SWEPT: std::sync::Once = std::sync::Once::new();
    SWEPT.call_once(sweep_hls_dir);
    Some(std::env::temp_dir().join("Echo").join("hls"))
}

/// Удаляет брошенные спул-файлы (например, после аварийного закрытия).
/// Вызывается один раз, при первом открытии спула.
fn sweep_hls_dir() {
    // Не зовём `hls_dir()`: `Once::call_once` нереентерабелен, и вызов из
    // собственного замыкания зависает навсегда. Считаем путь напрямую.
    let dir = std::env::temp_dir().join("Echo").join("hls");
    let Ok(entries) = std::fs::read_dir(&dir) else { return };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("hls_") || !name.ends_with(".part") { continue; }
        let stale = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .is_some_and(|age| age.as_secs() > 6 * 60 * 60);
        if stale {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    trim_cover_cache(&dir, None);
}

/// Remove only cached SoundCloud artwork from the temporary directory.
pub fn trim_cover_cache(dir: &Path, protected: Option<&Path>) {
    const MAX_BYTES: u64 = 64 * 1024 * 1024;
    const MAX_FILES: usize = 512;
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some(id) = name.strip_prefix("cover-").and_then(|s| s.strip_suffix(".jpg")) else { continue };
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) { continue; }
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() { continue; }
        files.push((meta.modified().unwrap_or(std::time::UNIX_EPOCH), entry.path(), meta.len()));
    }
    let mut bytes: u64 = files.iter().map(|f| f.2).sum();
    let mut count = files.len();
    files.sort_by_key(|f| f.0);
    for (_, path, size) in files {
        if bytes <= MAX_BYTES && count <= MAX_FILES { break; }
        if protected == Some(path.as_path()) { continue; }
        if std::fs::remove_file(path).is_ok() {
            bytes = bytes.saturating_sub(size);
            count -= 1;
        }
    }
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn unique_stem(name: &str) -> String {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let safe: String = name
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let safe = safe.trim_matches('_');
    let safe = if safe.is_empty() { "file" } else { safe };
    let stem: String = safe.chars().take(48).collect();
    format!("{stem}_{stamp:x}_{n}")
}

pub fn ensure_tracks_dir() -> Option<PathBuf> {
    let dir = tracks_dir()?;
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

pub fn ensure_covers_dir() -> Option<PathBuf> {
    let dir = covers_dir()?;
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

/// Копирует файл в каталог библиотеки и возвращает путь копии.
/// Если исходник уже внутри библиотеки — возвращает его как есть.
pub fn import_track(src: &Path) -> Option<PathBuf> {
    let dir = ensure_tracks_dir()?;
    if src.parent() == Some(dir.as_path()) {
        return Some(src.to_path_buf());
    }
    let ext = src.extension().and_then(|e| e.to_str()).unwrap_or("bin").to_ascii_lowercase();
    let stem = src.file_stem().and_then(|s| s.to_str()).unwrap_or("track");
    let dst = dir.join(format!("{}.{}", unique_stem(stem), ext));
    std::fs::copy(src, &dst).ok()?;
    Some(dst)
}

/// Копирует картинку в каталог обложек. Обложка остаётся в библиотеке,
/// даже если исходный файл потом удалят.
pub fn import_cover(src: &Path) -> Option<PathBuf> {
    let dir = ensure_covers_dir()?;
    if src.parent() == Some(dir.as_path()) {
        return Some(src.to_path_buf());
    }
    let ext = src
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("png")
        .to_ascii_lowercase();
    let stem = src.file_stem().and_then(|s| s.to_str()).unwrap_or("cover");
    let dst = dir.join(format!("{}.{}", unique_stem(stem), ext));
    std::fs::copy(src, &dst).ok()?;
    Some(dst)
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Playlist {
    pub name: String,
    /// Пути уже внутри библиотеки (`%APPDATA%\Echo\tracks`).
    #[serde(default)]
    pub tracks: Vec<PathBuf>,
    #[serde(default)]
    pub streams: Vec<u64>,
    #[serde(default)]
    pub order: Vec<FavoriteRef>,
    /// Копия обложки внутри `%APPDATA%\Echo\covers`.
    #[serde(default)]
    pub cover: Option<PathBuf>,
}

/// Трек SoundCloud, запомненный в библиотеке: ссылка и метаданные,
/// без скачанного аудио. `file` заполняется только если пользователь
/// кэшировал файл явно.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ScEntry {
    pub id: u64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub duration_ms: u64,
    /// Постоянная ссылка страницы трека (`permalink_url`), не медиа-URL.
    pub permalink: String,
    #[serde(default)]
    pub artwork: Option<String>,
    /// Локальный файл, если такой уже есть.
    #[serde(default)]
    pub file: Option<PathBuf>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct ScLinkHistoryItem {
    pub url: String,
    pub title: String,
    pub artist: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct WaveSource {
    pub url: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub tracks: Vec<ScEntry>,
    #[serde(default = "wave_source_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub checked_at: u64,
}

fn wave_source_enabled() -> bool { true }

impl ScEntry {
    /// Подпись для списка: «артист — название».
    #[allow(dead_code)] // используется UI, когда список SoundCloud подключён
    pub fn label(&self) -> String {
        if self.artist.is_empty() {
            self.title.clone()
        } else {
            format!("{} — {}", self.artist, self.title)
        }
    }

    #[allow(dead_code)]
    pub fn duration_label(&self) -> String {
        let s = self.duration_ms / 1000;
        format!("{:02}:{:02}", s / 60, s % 60)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value")]
pub enum FavoriteRef {
    Local(PathBuf),
    SoundCloud(u64),
}

/// Всё, что Echo помнит между запусками.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Library {
    #[serde(default)]
    pub wave_discovered: Vec<u64>,
    #[serde(default)]
    pub wave_sources: Vec<WaveSource>,
    #[serde(default)]
    pub wave_excluded: Vec<u64>,
    /// SoundCloud IDs прослушанных треков волны.
    #[serde(default)]
    pub wave_heard: Vec<u64>,
    /// Основная очередь в порядке добавления.
    #[serde(default)]
    pub queue: Vec<PathBuf>,
    /// Отмеченные сердечком треки.
    #[serde(default)]
    pub favorites: Vec<PathBuf>,
    /// Пользовательские плейлисты, порядок сохраняется.
    #[serde(default)]
    pub playlists: Vec<Playlist>,
    #[serde(default)]
    pub volume: Option<f32>,
    #[serde(default)]
    pub output_device: Option<String>,
    #[serde(default)]
    pub eq: Option<[f32; 3]>,
    #[serde(default)]
    pub shuffle: Option<bool>,
    /// Идентификатор акцента интерфейса (см. `AccentPresets` в theme.slint).
    #[serde(default)]
    pub accent: Option<String>,
    #[serde(default)]
    pub accent_gradient: Option<[u32; 2]>,
    #[serde(default)]
    pub player_panel_visible: Option<bool>,
    #[serde(default)]
    pub gradient: Option<[u32; 2]>,
    #[serde(default)]
    pub background_image: Option<PathBuf>,
    #[serde(default)]
    pub background_opacity: Option<f32>,
    #[serde(default)]
    pub listening_history: Vec<FavoriteRef>,
    /// SoundCloud-треки как ссылки + метаданные (не mp3).
    #[serde(default)]
    pub soundcloud: Vec<ScEntry>,
    /// ID избранных SoundCloud-треков. Отсутствие поля означает старый формат.
    #[serde(default)]
    pub sc_favorites: Option<Vec<u64>>,
    #[serde(default)]
    pub favorite_order: Vec<FavoriteRef>,
    #[serde(default)]
    pub profile_name: Option<String>,
    #[serde(default)]
    pub profile_avatar: Option<PathBuf>,
    /// Горячие клавиши: действие -> клавиша (например, "play-pause" -> "Space").
    #[serde(default)]
    pub hotkeys: HashMap<String, String>,
    /// Последние поисковые запросы SoundCloud, от новых к старым.
    #[serde(default)]
    pub search_history: Vec<String>,
    /// Недавние поиски по ссылке: показываем название и автора, а не URL.
    #[serde(default)]
    pub link_history: Vec<ScLinkHistoryItem>,
}

impl Playlist {
    pub fn entries(&self) -> Vec<FavoriteRef> {
        let all: Vec<_> = self.tracks.iter().cloned().map(FavoriteRef::Local)
            .chain(self.streams.iter().copied().map(FavoriteRef::SoundCloud)).collect();
        let mut remaining: std::collections::HashSet<_> = all.iter().cloned().collect();
        self.order.iter().chain(&all).filter(|r| remaining.remove(*r)).cloned().collect()
    }

    pub fn add_stream(&mut self, id: u64) -> usize {
        if self.streams.contains(&id) { return 0; }
        self.order = self.entries();
        self.streams.push(id);
        self.order.push(FavoriteRef::SoundCloud(id));
        1
    }
}

impl Library {
    pub fn prune_wave_metadata(&mut self) {
        let mut keep: std::collections::HashSet<u64> = self.sc_favorite_ids().into_iter().collect();
        keep.extend(self.playlists.iter().flat_map(|p| p.streams.iter().copied()));
        keep.extend(self.listening_history.iter().filter_map(|r| match r {
            FavoriteRef::SoundCloud(id) => Some(*id), _ => None,
        }));
        keep.extend(self.soundcloud.iter().filter(|e| e.file.is_some()).map(|e| e.id));
        let remove: std::collections::HashSet<_> = self.wave_discovered.iter()
            .copied().filter(|id| !keep.contains(id)).collect();
        self.soundcloud.retain(|e| !remove.contains(&e.id));
        self.wave_discovered.retain(|id| !remove.contains(id));
    }

    pub fn remember_search(&mut self, query: &str) {
        let query = query.trim();
        if query.is_empty() { return; }
        let folded = query.to_lowercase();
        self.search_history.retain(|q| q.to_lowercase() != folded);
        self.search_history.insert(0, query.to_string());
        self.search_history.truncate(5);
    }

    pub fn remember_link(&mut self, url: &str, title: &str, artist: &str) {
        let url = url.trim();
        if url.is_empty() || title.trim().is_empty() { return; }
        self.link_history.retain(|entry| !entry.url.eq_ignore_ascii_case(url));
        self.link_history.insert(0, ScLinkHistoryItem {
            url: url.to_string(),
            title: title.trim().to_string(),
            artist: artist.trim().to_string(),
        });
        self.link_history.truncate(5);
    }
    pub fn ordered_favorites(&self) -> Vec<FavoriteRef> {
        let mut available: Vec<FavoriteRef> = self.favorites.iter().cloned().map(FavoriteRef::Local).collect();
        available.extend(self.sc_favorite_ids().into_iter().map(FavoriteRef::SoundCloud));
        let mut result = Vec::new();
        let available_set: std::collections::HashSet<_> = available.iter().cloned().collect();
        let mut seen = std::collections::HashSet::new();
        for item in self.favorite_order.iter().chain(available.iter()) {
            if available_set.contains(item) && seen.insert(item.clone()) {
                result.push(item.clone());
            }
        }
        result
    }

    pub fn move_favorite(&mut self, from: usize, to: usize) -> bool {
        let mut order = self.ordered_favorites();
        if from >= order.len() || to >= order.len() || from == to { return false; }
        let item = order.remove(from);
        order.insert(to, item);
        self.favorite_order = order;
        true
    }

    fn update_favorite_order(&mut self, mut order: Vec<FavoriteRef>, item: FavoriteRef, added: bool) {
        order.retain(|entry| entry != &item);
        if added { order.insert(0, item); }
        self.favorite_order = order;
    }

    pub fn toggle_local_favorite(&mut self, path: PathBuf) -> bool {
        let order = self.ordered_favorites();
        let added = if let Some(pos) = self.favorites.iter().position(|p| p == &path) {
            self.favorites.remove(pos);
            false
        } else {
            self.favorites.insert(0, path.clone());
            true
        };
        self.update_favorite_order(order, FavoriteRef::Local(path), added);
        added
    }

    /// Переключить SoundCloud-трек в избранном по идентификатору.
    pub fn toggle_sc_favorite_by_id(&mut self, id: u64) -> bool {
        let order = self.ordered_favorites();
        let mut ids = self.sc_favorite_ids();
        let added = if let Some(pos) = ids.iter().position(|x| *x == id) {
            ids.remove(pos);
            false
        } else {
            ids.insert(0, id);
            true
        };
        self.sc_favorites = Some(ids);
        self.update_favorite_order(order, FavoriteRef::SoundCloud(id), added);
        added
    }

    pub fn load() -> Library {
        let Some(path) = store_file() else { return Library::default() };
        let Ok(bytes) = std::fs::read(&path) else { return Library::default() };
        Self::from_bytes(&bytes)
    }

    fn from_bytes(bytes: &[u8]) -> Library {
        let mut lib: Library = serde_json::from_slice(bytes).unwrap_or_default();

        // Треки живут копиями в библиотеке, поэтому их пропажу с диска не вычищаем
        // молча только если файл действительно отсутствует — тогда убираем ссылку.
        lib.queue.retain(|p| p.is_file());
        lib.favorites.retain(|p| p.is_file());
        // Старый формат считал все сохранённые записи избранными. Фиксируем
        // этот снимок до того, как прослушивание добавит новые записи.
        let known: std::collections::HashSet<u64> = lib.soundcloud.iter().map(|e| e.id).collect();
        let ids = lib.sc_favorites.get_or_insert_with(|| lib.soundcloud.iter().map(|e| e.id).collect());
        let mut seen = std::collections::HashSet::new();
        ids.retain(|id| known.contains(id) && seen.insert(*id));
        for pl in &mut lib.playlists {
            pl.streams.retain(|id| known.contains(id));
            pl.tracks.retain(|p| p.is_file());
            pl.order = pl.entries();
            if pl.cover.as_ref().is_some_and(|c| !c.is_file()) {
                pl.cover = None;
            }
        }
        // Порядок избранного — единый список локальных и сетевых записей.
        let order = lib.ordered_favorites();
        lib.favorite_order = order;
        if lib.profile_avatar.as_ref().is_some_and(|p| !p.is_file()) {
            lib.profile_avatar = None;
        }
        lib
    }

    pub fn profile_name(&self) -> String {
        self.profile_name.clone().unwrap_or_else(|| "User".to_string())
    }

    pub fn save(&self) {
        let Some(path) = store_file() else { return };
        if let Err(error) = self.save_to(&path) {
            eprintln!("Не удалось сохранить библиотеку: {error}");
        }
    }

    fn save_to(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let json = serde_json::to_vec_pretty(self)?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, &json)?;
        std::fs::rename(&tmp, path)
    }

    pub fn add_playlist_tracks(&mut self, index: usize, paths: impl IntoIterator<Item = PathBuf>) -> Option<usize> {
        let playlist = self.playlists.get_mut(index)?;
        playlist.order = playlist.entries();
        let mut added = 0;
        for path in paths {
            if !playlist.tracks.contains(&path) {
                playlist.order.push(FavoriteRef::Local(path.clone()));
                playlist.tracks.push(path);
                added += 1;
            }
        }
        Some(added)
    }

    pub fn remove_playlist_track(&mut self, playlist: usize, track: usize) -> Option<PathBuf> {
        let pl = self.playlists.get_mut(playlist)?;
        if track >= pl.tracks.len() { return None; }
        let path = pl.tracks.remove(track);
        pl.order = pl.entries();
        Some(path)
    }

    pub fn remove_playlist(&mut self, index: usize) -> Option<Playlist> {
        (index < self.playlists.len()).then(|| self.playlists.remove(index))
    }

    /// Индекс плейлиста по имени.
    pub fn playlist_index(&self, name: &str) -> Option<usize> {
        self.playlists.iter().position(|p| p.name == name)
    }

    /// Последние добавленные треки в обратном порядке (свежие первыми).
    pub fn recent_tracks(&self, limit: usize) -> Vec<PathBuf> {
        self.queue.iter().rev().take(limit).cloned().collect()
    }

    pub fn add_search_track(&mut self, index: usize, entry: ScEntry) -> usize {
        if index >= self.playlists.len() { return 0; }
        if self.sc_favorites.is_none() {
            self.sc_favorites = Some(self.sc_favorite_ids());
        }
        let id = entry.id;
        self.remember_sc(entry);
        self.playlists[index].add_stream(id)
    }

    /// Дописывает (или обновляет) SoundCloud-трек по `id`.
    /// Старая запись с той же ссылкой заменяется, порядок сохраняется.
    #[allow(dead_code)] // публичный API библиотеки для UI
    pub fn remember_sc(&mut self, entry: ScEntry) {
        if let Some(existing) = self.soundcloud.iter_mut().find(|e| e.id == entry.id) {
            let file = existing.file.take();
            *existing = entry;
            if existing.file.is_none() {
                existing.file = file;
            }
            return;
        }
        self.soundcloud.push(entry);
    }

    /// Привязывает локальный файл к уже сохранённой ссылке, если он появился.
    #[allow(dead_code)]
    pub fn bind_sc_file(&mut self, id: u64, file: PathBuf) {
        if let Some(entry) = self.soundcloud.iter_mut().find(|e| e.id == id) {
            entry.file = Some(file);
        }
    }

    // ── Избранное SoundCloud ─────────────────────────────────────────────
    // При загрузке старого файла список фиксируется по сохранённым записям.
    // Резервный вариант для неинициализированной библиотеки — весь soundcloud.

    #[allow(dead_code)]
    pub fn sc_favorite_ids(&self) -> Vec<u64> {
        match &self.sc_favorites {
            Some(ids) => ids.clone(),
            None => self.soundcloud.iter().map(|e| e.id).collect(),
        }
    }

    /// Записи избранного в порядке добавления и с их метаданными.
    #[allow(dead_code)]
    pub fn sc_favorites(&self) -> Vec<ScEntry> {
        let ids = self.sc_favorite_ids();
        ids.iter()
            .filter_map(|id| self.soundcloud.iter().find(|e| e.id == *id).cloned())
            .collect()
    }

    /// Сохраняет трек в избранное (или снимает) и запоминает метаданные.
    /// Возвращает `true`, если трек теперь в избранном.
    #[allow(dead_code)]
    pub fn toggle_sc_favorite(&mut self, entry: ScEntry) -> bool {
        let id = entry.id;
        let added = self.toggle_sc_favorite_by_id(id);
        self.remember_sc(entry);
        added
    }

    /// Снимает трек с избранного, оставляя метаданные в библиотеке.
    #[allow(dead_code)]
    pub fn remove_sc_favorite(&mut self, id: u64) -> bool {
        let mut ids = self.sc_favorite_ids();
        let before = ids.len();
        ids.retain(|x| *x != id);
        let removed = ids.len() != before;
        self.sc_favorites = Some(ids);
        self.favorite_order.retain(|entry| entry != &FavoriteRef::SoundCloud(id));
        removed
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: u64) -> ScEntry {
        ScEntry {
            id,
            title: format!("Track {id}"),
            artist: "Artist".into(),
            duration_ms: 1000,
            permalink: format!("https://soundcloud.com/artist/{id}"),
            artwork: None,
            file: None,
        }
    }

    #[test]
    fn search_to_playlist_preserves_favorites_after_reload() {
        let mut lib = Library::default();
        lib.soundcloud.push(entry(2));
        lib.playlists.push(serde_json::from_str(r#"{"name":"mix"}"#).unwrap());
        assert_eq!(lib.add_search_track(0, entry(7)), 1);
        assert_eq!(lib.add_search_track(0, entry(7)), 0);
        let restored = Library::from_bytes(&serde_json::to_vec(&lib).unwrap());
        assert_eq!(restored.sc_favorite_ids(), vec![2]);
        assert_eq!(restored.playlists[0].entries(), vec![FavoriteRef::SoundCloud(7)]);
        assert!(restored.soundcloud.iter().any(|e| e.id == 7));
    }

    #[test]
    fn mixed_playlist_survives_reload_without_download_or_favorite() {
        let mut lib = Library::default();
        lib.soundcloud.push(entry(7));
        lib.sc_favorites = Some(vec![]);
        lib.playlists.push(serde_json::from_str(r#"{"name":"mix"}"#).unwrap());
        assert_eq!(lib.playlists[0].add_stream(7), 1);
        assert_eq!(lib.playlists[0].add_stream(7), 0);
        let file = std::env::current_exe().unwrap();
        lib.add_playlist_tracks(0, [file.clone()]);
        let restored = Library::from_bytes(&serde_json::to_vec(&lib).unwrap());
        assert_eq!(restored.playlists[0].entries(), vec![FavoriteRef::SoundCloud(7), FavoriteRef::Local(file)]);
    }

    #[test]
    fn legacy_favorites_are_fixed_when_loading_before_remembering_played_tracks() {
        let json = serde_json::json!({"soundcloud": [entry(1), entry(2)]});
        let mut library = Library::from_bytes(&serde_json::to_vec(&json).unwrap());
        assert_eq!(library.sc_favorite_ids(), vec![1, 2]);

        library.remember_sc(entry(3));
        assert_eq!(library.sc_favorite_ids(), vec![1, 2]);

        let restored = Library::from_bytes(&serde_json::to_vec(&library).unwrap());
        assert_eq!(restored.sc_favorite_ids(), vec![1, 2]);
    }

    #[test]
    fn explicit_null_legacy_favorites_are_fixed_on_load() {
        let json = serde_json::json!({"soundcloud": [entry(1)], "sc_favorites": null});
        let mut library = Library::from_bytes(&serde_json::to_vec(&json).unwrap());
        assert_eq!(library.sc_favorites, Some(vec![1]));
        library.remember_sc(entry(2));
        assert_eq!(library.sc_favorite_ids(), vec![1]);
    }

    #[test]
    fn favorites_keep_order_and_remove_duplicates_or_unknown_ids_on_load() {
        let json = serde_json::json!({
            "soundcloud": [entry(1), entry(2)],
            "sc_favorites": [2, 1, 2, 99]
        });
        let library = Library::from_bytes(&serde_json::to_vec(&json).unwrap());
        assert_eq!(library.sc_favorite_ids(), vec![2, 1]);
    }

    #[test]
    fn explicit_empty_favorites_stay_empty_when_track_is_remembered() {
        let json = serde_json::json!({"soundcloud": [entry(1)], "sc_favorites": []});
        let mut library = Library::from_bytes(&serde_json::to_vec(&json).unwrap());
        library.remember_sc(entry(2));
        assert!(library.sc_favorite_ids().is_empty());
    }

    #[test]
    fn mixed_favorites_reorder_and_reconcile() {
        let local = PathBuf::from("track.mp3");
        let mut library = Library::default();
        library.favorites.push(local.clone());
        library.remember_sc(entry(1));
        library.sc_favorites = Some(vec![1]);
        assert_eq!(library.ordered_favorites(), vec![FavoriteRef::Local(local.clone()), FavoriteRef::SoundCloud(1)]);
        assert!(library.move_favorite(1, 0));
        assert_eq!(library.ordered_favorites(), vec![FavoriteRef::SoundCloud(1), FavoriteRef::Local(local)]);
        library.remove_sc_favorite(1);
        assert_eq!(library.ordered_favorites().len(), 1);
    }

    #[test]
    fn newly_liked_tracks_go_first_across_sources() {
        let local = PathBuf::from("track.mp3");
        let mut library = Library::default();
        assert!(library.toggle_local_favorite(local.clone()));
        assert!(library.toggle_sc_favorite(entry(1)));
        assert!(library.toggle_sc_favorite(entry(2)));
        assert_eq!(library.ordered_favorites(), vec![
            FavoriteRef::SoundCloud(2), FavoriteRef::SoundCloud(1), FavoriteRef::Local(local.clone())
        ]);
        assert!(!library.toggle_local_favorite(local.clone()));
        assert!(library.toggle_local_favorite(local.clone()));
        assert_eq!(library.ordered_favorites(), vec![
            FavoriteRef::Local(local), FavoriteRef::SoundCloud(2), FavoriteRef::SoundCloud(1)
        ]);
        assert!(!library.toggle_sc_favorite_by_id(2));
        assert!(library.toggle_sc_favorite_by_id(2));
        assert_eq!(library.ordered_favorites()[0], FavoriteRef::SoundCloud(2));
    }

    #[test]
    fn wave_metadata_is_pruned_only_when_unreferenced() {
        let mut library = Library::default();
        library.soundcloud = (1..=4).map(entry).collect();
        library.wave_discovered = vec![1, 2, 3];
        library.sc_favorites = Some(vec![1]);
        library.listening_history = vec![FavoriteRef::SoundCloud(2)];
        library.prune_wave_metadata();
        assert_eq!(library.soundcloud.iter().map(|e| e.id).collect::<Vec<_>>(), vec![1, 2, 4]);
        assert_eq!(library.wave_discovered, vec![1, 2]);
    }

    #[test]
    fn playlist_removal_does_not_change_queue_favorites_or_other_playlists() {
        let track = PathBuf::from("track.mp3");
        let mut library = Library::default();
        library.queue.push(track.clone());
        library.favorites.push(track.clone());
        library.playlists.push(Playlist { name: "one".into(), tracks: vec![track.clone(), track.clone()], cover: None, streams: vec![], order: vec![] });
        library.playlists.push(Playlist { name: "two".into(), tracks: vec![track.clone()], cover: None, streams: vec![], order: vec![] });

        assert_eq!(library.remove_playlist_track(0, 0), Some(track.clone()));
        assert_eq!(library.playlists[0].tracks, vec![track.clone()]);
        assert_eq!(library.playlists[1].tracks, vec![track.clone()]);
        assert_eq!(library.queue, vec![track.clone()]);
        assert_eq!(library.favorites, vec![track.clone()]);
        assert!(library.remove_playlist(0).is_some());
        assert_eq!(library.playlists[0].tracks, vec![track.clone()]);
        assert_eq!(library.queue, vec![track.clone()]);
        assert_eq!(library.favorites, vec![track]);
    }

    #[test]
    fn search_history_keeps_latest_unique() {
        let mut library = Library::default();
        library.remember_search("второй");
        library.remember_search("первый");
        library.remember_search("Второй");
        assert_eq!(library.search_history, vec!["Второй", "первый"]);
    }

    #[test]
    fn legacy_playlist_defaults_are_preserved() {
        let library: Library = serde_json::from_str(r#"{"playlists":[{"name":"old"}]}"#).unwrap();
        assert_eq!(library.playlists[0].name, "old");
        assert!(library.playlists[0].tracks.is_empty());
        assert!(library.playlists[0].cover.is_none());
        assert!(library.queue.is_empty());
        let restored: Library = serde_json::from_slice(&serde_json::to_vec(&library).unwrap()).unwrap();
        assert_eq!(restored.playlists[0].name, "old");
    }

    #[test]
    fn save_replaces_existing_file_and_preserves_playlists_on_reload() {
        let dir = std::env::temp_dir().join(format!("echo-playlist-test-{}", unique_stem("save")));
        std::fs::create_dir_all(&dir).unwrap();
        let track = dir.join("track.mp3");
        std::fs::write(&track, b"track").unwrap();
        let path = dir.join("library.json");
        let mut library = Library::default();
        library.queue.push(track.clone());
        library.playlists.push(Playlist { name: "mix".into(), tracks: vec![], cover: None, streams: vec![], order: vec![] });
        library.save_to(&path).unwrap();
        assert_eq!(library.add_playlist_tracks(0, vec![track.clone()]), Some(1));
        library.save_to(&path).unwrap();
        let restored = Library::from_bytes(&std::fs::read(&path).unwrap());
        assert_eq!(restored.queue, vec![track.clone()]);
        assert_eq!(restored.playlists[0].tracks, vec![track]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn playlist_track_operations_are_bounded_and_do_not_duplicate_tracks() {
        let a = PathBuf::from("a.mp3");
        let b = PathBuf::from("b.mp3");
        let mut library = Library::default();
        library.playlists.push(Playlist { name: "mix".into(), tracks: vec![a.clone()], cover: None, streams: vec![], order: vec![] });
        assert_eq!(library.add_playlist_tracks(0, vec![a.clone(), b.clone(), b.clone()]), Some(1));
        assert_eq!(library.add_playlist_tracks(1, vec![a.clone()]), None);
        assert_eq!(library.remove_playlist_track(0, 1), Some(b));
        assert_eq!(library.playlists[0].tracks, vec![a]);
        assert!(library.remove_playlist_track(0, 1).is_none());
        assert!(library.remove_playlist(1).is_none());
        assert!(library.remove_playlist(0).is_some());
    }
}
