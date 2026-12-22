#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod audio;
mod media_cache;
mod track_details;
mod hls;
mod warm;
mod mini_shape;
mod wave;
mod soundcloud;
mod store;
#[cfg(windows)]
mod global_key;

use audio::{AudioCmd, AudioEngine};
use rfd::FileDialog;
use slint::{ComponentHandle, Image, ModelRc, Timer, TimerMode, VecModel};
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc::channel;
use store::Library;

const DEFAULT_OUTPUT_LABEL: &str = "По умолчанию";

fn output_labels() -> ModelRc<slint::SharedString> {
    let names = std::iter::once(DEFAULT_OUTPUT_LABEL.to_string()).chain(audio::output_devices())
        .map(Into::into).collect::<Vec<slint::SharedString>>();
    ModelRc::from(Rc::new(VecModel::from(names)))
}

slint::include_modules!();

fn refresh_sc_history(window: &EchoWindow, library: &Library) {
    let queries = library.search_history.iter().filter(|query| soundcloud::track_link(query).is_none()).take(5).cloned()
        .map(slint::SharedString::from).collect::<Vec<_>>();
    let links = library.link_history.iter().take(5).map(|entry| {
        if entry.artist.is_empty() { entry.title.clone() }
        else { format!("{} — {}", entry.title, entry.artist) }
    }).map(slint::SharedString::from).collect::<Vec<_>>();
    window.set_sc_search_history(ModelRc::new(VecModel::from(queries)));
    window.set_sc_link_history(ModelRc::new(VecModel::from(links)));
}

fn open_project_github() {
    const URL: &str = "https://github.com/ryn67-glitch/Echo_Music";
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use std::ptr;
        #[link(name = "shell32")]
        extern "system" {
            fn ShellExecuteW(hwnd: isize, operation: *const u16, file: *const u16,
                parameters: *const u16, directory: *const u16, show_cmd: i32) -> isize;
        }
        let operation = std::ffi::OsStr::new("open").encode_wide().chain(Some(0)).collect::<Vec<_>>();
        let url = std::ffi::OsStr::new(URL).encode_wide().chain(Some(0)).collect::<Vec<_>>();
        unsafe { ShellExecuteW(0, operation.as_ptr(), url.as_ptr(), ptr::null(), ptr::null(), 1); }
    }
    #[cfg(not(windows))]
    {
        let command = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
        let _ = std::process::Command::new(command).arg(URL).spawn();
    }
}

/// Что ждёт выбора плейлиста в диалоге: файлы, один SoundCloud-трек
/// или целый плейлист SoundCloud.
enum Pending {
    Search(store::ScEntry),
    Files(Vec<PathBuf>),
    Stream(u64),
    Playlist(soundcloud::ScPlaylist),
}

/// Палитра акцентов интерфейса: id, подпись, основной и вторичный цвет
/// (вторичный идёт в градиенты). Порядок совпадает с `AccentPresets` в UI.
const ACCENTS: &[(&str, &str, u32, u32)] = &[
    ("violet", "Фиолетовый", 0xa8_55_f7, 0xc0_26_d3),
    ("blue", "Синий", 0x4f_7c_ff, 0x7c_3a_ed),
    ("cyan", "Голубой", 0x38_bd_f8, 0x0e_a5_e9),
    ("teal", "Бирюзовый", 0x2d_d4_bf, 0x14_b8_a6),
    ("red", "Красный", 0xf4_3f_5e, 0xe1_1d_48),
    ("pink", "Розовый", 0xec_48_99, 0xdb_27_77),
    ("green", "Зелёный", 0x22_c5_5e, 0x16_a3_4a),
    ("orange", "Оранжевый", 0xf9_73_16, 0xf5_9e_0b),
    ("white", "Белый", 0xff_ff_ff, 0xcb_d5_e1),
];

fn accent_rgb(rgb: u32) -> slint::Color {
    slint::Color::from_rgb_u8((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8)
}

fn accent_index(id: &str) -> usize {
    ACCENTS.iter().position(|a| a.0 == id).unwrap_or(0)
}

fn hex_color(value: &str) -> Option<u32> {
    let value = value.trim().trim_start_matches('#');
    if value.len() != 6 || !value.bytes().all(|b| b.is_ascii_hexdigit()) { return None; }
    u32::from_str_radix(value, 16).ok()
}

#[test]
fn gradient_endpoints() {
    assert_eq!([hex_color("#000000"), hex_color("FfFfff"), hex_color("ffzz00")], [Some(0), Some(0xffffff), None]);
}

fn format_time(seconds: f32) -> String {
    let total = seconds.max(0.0).round() as u64;
    format!("{:02}:{:02}", total / 60, total % 60)
}

fn track_title(path: &Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| path.display().to_string())
}

/// Длительность без открытия аудиоустройства: только декодер.
fn probe_duration(path: &Path) -> Option<f32> {
    media_cache::get(path).duration
}

fn collect_audio(dir: &Path, out: &mut Vec<PathBuf>, depth: usize) {
    if depth > 8 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_audio(&p, out, depth + 1);
        } else if audio::is_audio(&p) {
            out.push(p);
        }
    }
}

fn load_cover(path: &Path) -> Option<Image> {
    load_sized_image(path, 256, 256)
}

fn load_sized_image(path: &Path, max_width: u32, max_height: u32) -> Option<Image> {
    let image = image::open(path).ok()?;
    let image = if image.width() > max_width || image.height() > max_height {
        image.thumbnail(max_width, max_height)
    } else { image };
    let pixels = image.to_rgba8();
    let buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
        pixels.as_raw(), pixels.width(), pixels.height());
    Some(Image::from_rgba8(buffer))
}

fn load_background(path: &Path) -> Option<Image> {
    load_sized_image(path, 1920, 1080)
}

fn cover_colors(image: &Image) -> Option<(slint::Color, slint::Color)> {
    let pixels = image.to_rgba8()?;
    let (width, height) = (pixels.width() as usize, pixels.height() as usize);
    if width == 0 || height == 0 { return None; }
    let mut sums = [[0u64; 4]; 2];
    for y in (0..height).step_by((height / 24).max(1)) {
        for x in (0..width).step_by((width / 24).max(1)) {
            let pixel = pixels.as_slice()[y * width + x];
            let weight = u64::from(pixel.a);
            let sum = &mut sums[usize::from(y >= height / 2)];
            sum[0] += u64::from(pixel.r) * weight;
            sum[1] += u64::from(pixel.g) * weight;
            sum[2] += u64::from(pixel.b) * weight;
            sum[3] += weight;
        }
    }
    let color = |sum: [u64; 4]| {
        let n = sum[3].max(1);
        slint::Color::from_rgb_u8((sum[0] / n) as u8, (sum[1] / n) as u8, (sum[2] / n) as u8)
    };
    Some((color(sums[0]), color(sums[1])))
}

fn update_cover_colors(window: &EchoWindow, image: Option<&Image>) {
    let (top, bottom) = image.and_then(cover_colors)
        .unwrap_or_else(|| (window.get_accent(), window.get_accent_2()));
    window.set_cover_top(top);
    window.set_cover_bottom(bottom);
}

/// Read embedded artwork from local audio tags. Cache misses as well as images.
fn local_cover(path: &Path) -> Option<Image> {
    media_cache::get(path).cover
}

fn update_track_media(model: &VecModel<TrackItem>, index: usize, media: media_cache::Media) {
    use slint::Model;
    let Some(mut item) = model.row_data(index) else { return };
    if let Some(duration) = media.duration { item.duration = format_time(duration).into(); }
    if let Some(cover) = media.cover {
        item.artwork = cover;
        item.has_artwork = true;
    }
    model.set_row_data(index, item);
}

fn start_rows(rows: &[store::FavoriteRef], lib: &store::Library, index: usize) -> Option<AudioCmd> {
    let mut items = Vec::new();
    let mut selected = None;
    for (row_index, row) in rows.iter().enumerate() {
        let item = match row {
            store::FavoriteRef::Local(path) => Some(audio::Item::Local(path.clone())),
            store::FavoriteRef::SoundCloud(id) => lib.soundcloud.iter().find(|e| e.id == *id)
                .map(|e| audio::Item::Cloud(audio::StreamRequest::from_entry(e))),
        };
        if let Some(item) = item {
            if row_index == index { selected = Some(items.len()); }
            items.push(item);
        }
    }
    selected.map(|i| AudioCmd::Start(items, i))
}

fn queue_item(entry: &store::FavoriteRef, lib: &store::Library) -> Option<audio::Item> {
    match entry {
        store::FavoriteRef::Local(path) => Some(audio::Item::Local(path.clone())),
        store::FavoriteRef::SoundCloud(id) => lib.soundcloud.iter().find(|e| e.id == *id)
            .map(|e| audio::Item::Cloud(audio::StreamRequest::from_entry(e))),
    }
}

fn wave_seeds(lib: &Library) -> Vec<String> {
    let mut seeds = Vec::new();
    for entry in lib.listening_history.iter().chain(lib.ordered_favorites().iter()) {
        let query = match entry {
            store::FavoriteRef::SoundCloud(id) => lib.soundcloud.iter().find(|e| e.id == *id)
                .map(|e| if e.artist.trim().is_empty() { e.title.clone() } else { e.artist.clone() }),
            store::FavoriteRef::Local(path) => {
                let title = track_title(path);
                Some(title.split_once(" — ").or_else(|| title.split_once(" - "))
                    .map_or_else(|| title.clone(), |(artist, _)| artist.trim().to_string()))
            }
        };
        if let Some(query) = query {
            let query = query.trim().to_string();
            if !query.is_empty() && !seeds.iter().any(|s: &String| s.eq_ignore_ascii_case(&query)) {
                seeds.push(query);
                if seeds.len() == 12 { break; }
            }
        }
    }
    seeds
}

fn request_wave(wave: &mut wave::Wave) {
    if let Some(query) = wave.next_query() {
        let generation = wave.generation;
        SC_CMD.with(|c| { let _ = c.borrow().send(ScCmd::Wave(generation, query)); });
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs()
}

fn wave_source_rows(lib: &Library) -> Vec<WaveSourceItem> {
    lib.wave_sources.iter().enumerate().map(|(i, s)| WaveSourceItem {
        index: i as i32, title: s.title.clone().into(),
        subtitle: format!("{} треков", s.tracks.len()).into(), enabled: s.enabled,
    }).collect()
}

fn wave_blocked(lib: &Library) -> std::collections::HashSet<u64> {
    let mut blocked: std::collections::HashSet<_> = lib.wave_excluded.iter().copied().collect();
    blocked.extend(lib.wave_sources.iter().filter(|s| !s.enabled)
        .flat_map(|s| s.tracks.iter().map(|t| t.id)));
    for id in lib.wave_sources.iter().filter(|s| s.enabled).flat_map(|s| s.tracks.iter().map(|t| t.id)) {
        blocked.remove(&id);
    }
    blocked
}

fn feed_source_wave(wave: &mut wave::Wave, engine: &AudioEngine) -> bool {
    let mut added = false;
    let mut count = 0;
    while count < 6 {
        let Some(track) = wave.source_pool.pop() else { break };
        if !wave.seen.insert(track.id) { continue; }
        count += 1;
        added = true;
        wave.owned.insert(track.id);
        let req = audio::StreamRequest::from_track(&track);
        wave.tracks.insert(track.id, track);
        if wave.first.is_none() {
            wave.first = Some(req.id);
            wave.requested_at = Some(std::time::Instant::now());
            engine.send(AudioCmd::PlayStream(req));
        } else {
            engine.send(AudioCmd::EnqueueWave(audio::Item::Cloud(req)));
        }
    }
    added
}

fn schedule_source(url: &str, pending: &RefCell<std::collections::HashSet<String>>,
    attempts: &RefCell<std::collections::HashMap<String, u64>>) {
    if !pending.borrow_mut().insert(url.to_string()) { return; }
    attempts.borrow_mut().insert(url.to_string(), unix_now());
    SC_CMD.with(|c| { let _ = c.borrow().send(ScCmd::Source(url.to_string())); });
}

fn cached_cover(id: u64) -> Option<Image> {
    let path = store::hls_dir()?.join(format!("cover-{id}.jpg"));
    media_cache::picture(&path)
}

fn fetch_cover(id: u64, url: &str) -> Option<()> {
    let dir = store::hls_dir()?;
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join(format!("cover-{id}.jpg"));
    if !path.is_file() {
        let response = ureq::get(url).call().ok()?;
        use std::io::Read;
        let mut reader = response.into_reader().take(2 * 1024 * 1024 + 1);
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut reader, &mut bytes).ok()?;
        if bytes.is_empty() || bytes.len() > 2 * 1024 * 1024 { return None; }
        let tmp = path.with_extension("part");
        std::fs::write(&tmp, bytes).ok()?;
        std::fs::rename(tmp, &path).ok()?;
        static WRITES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        if WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % 16 == 0 {
            store::trim_cover_cache(&dir, Some(&path));
        }
    }
    Some(())
}

/// Человекочитаемое имя горячей клавиши по `event.text` из Slint.
/// Регулярные символы показываем как есть (в верхнем регистре), управляющие
/// и функциональные коды (приватная область PUA) — по имени из таблицы Slint.
fn key_display_name(raw: &str) -> String {
    let mut chars = raw.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        let name = match c {
            '\u{0008}' => "Backspace",
            '\u{0009}' => "Tab",
            '\u{000a}' => "Enter",
            '\u{001b}' => "Escape",
            '\u{007f}' => "Delete",
            '\u{0020}' => "Space",
            '\u{F700}' => "↑",
            '\u{F701}' => "↓",
            '\u{F702}' => "←",
            '\u{F703}' => "→",
            '\u{F704}'..='\u{F71B}' => {
                // В таблице Slint F-клавиши смещены на 4 кодовые позиции от 0xF700:
                // F1 = 0xF704, F2 = 0xF705, …, F24 = 0xF71B.
                let n = (c as u32) - 0xF700 - 3;
                return format!("F{n}");
            }
            '\u{F727}' => "Insert",
            '\u{F729}' => "Home",
            '\u{F72B}' => "End",
            '\u{F72C}' => "PageUp",
            '\u{F72D}' => "PageDown",
            '\u{F72F}' => "ScrollLock",
            '\u{F735}' => "Menu",
            _ if c.is_control() => return raw.to_string(),
            _ => {
                if c.is_alphabetic() {
                    return c.to_uppercase().to_string();
                }
                return c.to_string();
            }
        };
        return name.to_string();
    }
    raw.to_string()
}

#[test]
fn key_display_name_readable() {
    assert_eq!(key_display_name("\u{F704}"), "F1");
    assert_eq!(key_display_name("\u{F70F}"), "F12");
    assert_eq!(key_display_name("\u{001b}"), "Escape");
    assert_eq!(key_display_name("\u{0020}"), "Space");
    assert_eq!(key_display_name("a"), "A");
    assert_eq!(key_display_name("!"), "!");
    assert_eq!(key_display_name("\u{F700}"), "↑");
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Dashboard,
    Home,
    Favorites,
    Playlists,
    Playlist(usize),
    Local,
    SoundCloud,
}

impl Page {
    fn id(self) -> &'static str {
        match self {
            Page::Dashboard => "dashboard",
            Page::Home => "home",
            Page::Favorites => "favorites",
            Page::Playlists => "playlists",
            Page::Playlist(_) => "playlist",
            Page::Local => "local",
            Page::SoundCloud => "soundcloud",
        }
    }
}

/// Пути, которые сейчас видны на странице.
fn view_paths(lib: &Library, page: Page) -> Vec<PathBuf> {
    match page {
        Page::Favorites => lib
            .queue
            .iter()
            .filter(|p| lib.favorites.contains(p))
            .cloned()
            .collect(),
        Page::Playlist(i) => lib.playlists.get(i).map(|p| p.tracks.clone()).unwrap_or_default(),
        Page::Dashboard | Page::Playlists | Page::SoundCloud => Vec::new(),
        _ => lib.queue.clone(),
    }
}

fn sc_items(list: &[soundcloud::ScTrack], chosen: &BTreeSet<usize>, saved_ids: &[u64]) -> Vec<ScItem> {
    list.iter()
        .enumerate()
        .map(|(i, t)| ScItem {
            index: i as i32,
            title: t.title.as_str().into(),
            artist: t.artist.as_str().into(),
            duration: t.duration_label().into(),
            chosen: chosen.contains(&i),
            saved: saved_ids.contains(&t.id),
            artwork: Image::default(),
            has_artwork: false,
        })
        .collect()
}

fn page_after_playlist_removal(page: Page, removed: usize) -> Page {
    match page {
        Page::Playlist(i) if i == removed => Page::Playlists,
        Page::Playlist(i) if i > removed => Page::Playlist(i - 1),
        other => other,
    }
}

#[cfg(test)]
mod playlist_navigation_tests {
    use super::{page_after_playlist_removal, Page};

    #[test]
    fn removing_open_playlist_returns_to_list_even_if_another_follows() {
        assert!(page_after_playlist_removal(Page::Playlist(0), 0) == Page::Playlists);
    }

    #[test]
    fn removing_an_earlier_playlist_keeps_the_same_playlist_open() {
        assert!(page_after_playlist_removal(Page::Playlist(2), 0) == Page::Playlist(1));
    }

    #[test]
    fn removing_a_later_playlist_or_from_another_page_keeps_page() {
        assert!(page_after_playlist_removal(Page::Playlist(0), 1) == Page::Playlist(0));
        assert!(page_after_playlist_removal(Page::Home, 0) == Page::Home);
    }
}

const PAGE_HINT_EMPTY: &str = "";

fn main() -> Result<(), slint::PlatformError> {
    let window = EchoWindow::new()?;
    let mini = MiniPlayer::new()?;
    let (engine, _track_rx) = AudioEngine::new();
    let engine = Rc::new(engine);

    #[cfg(windows)]
    let global_play = {
        let commands = engine.command_sender();
        global_key::GlobalHotkey::spawn(move || {
            let _ = commands.send(AudioCmd::TogglePause);
        })
    };
    #[cfg(windows)]
    let global_next = {
        let commands = engine.command_sender();
        global_key::GlobalHotkey::spawn(move || { let _ = commands.send(AudioCmd::Next); })
    };
    #[cfg(windows)]
    let global_prev = {
        let commands = engine.command_sender();
        global_key::GlobalHotkey::spawn(move || { let _ = commands.send(AudioCmd::Prev); })
    };

    let lib: Rc<RefCell<Library>> = Rc::new(RefCell::new(Library::load()));
    let wave = Rc::new(RefCell::new(wave::Wave::default()));
    let wave_sources = Rc::new(VecModel::<WaveSourceItem>::default());
    window.set_wave_sources(ModelRc::from(wave_sources.clone()));
    wave_sources.set_vec(wave_source_rows(&lib.borrow()));
    let source_pending = Rc::new(RefCell::new(std::collections::HashSet::<String>::new()));
    let source_attempts = Rc::new(RefCell::new(std::collections::HashMap::<String, u64>::new()));
    let page: Rc<RefCell<Page>> = Rc::new(RefCell::new(Page::Dashboard));
    let selected: Rc<RefCell<BTreeSet<usize>>> = Rc::new(RefCell::new(BTreeSet::new()));
    let view: Rc<RefCell<Vec<PathBuf>>> = Rc::new(RefCell::new(Vec::new()));

    // Состояние окна создания плейлиста.
    let create_cover: Rc<RefCell<Option<PathBuf>>> = Rc::new(RefCell::new(None));
    let create_tracks: Rc<RefCell<BTreeSet<usize>>> = Rc::new(RefCell::new(BTreeSet::new()));

    // Результаты SoundCloud и выбранные в них.
    let sc_results: Rc<RefCell<Vec<soundcloud::ScTrack>>> = Rc::new(RefCell::new(Vec::new()));
    let sc_chosen: Rc<RefCell<BTreeSet<usize>>> = Rc::new(RefCell::new(BTreeSet::new()));
    let pending_link_history = Rc::new(RefCell::new(None::<String>));
    // SoundCloud-строки идут после локальных в общем списке избранного.
    let sc_favorite_view: Rc<RefCell<Vec<store::ScEntry>>> = Rc::new(RefCell::new(Vec::new()));
    // Порядок строк «Избранного»: единый список локальных и сетевых записей.
    let row_order: Rc<RefCell<Vec<store::FavoriteRef>>> = Rc::new(RefCell::new(Vec::new()));
    let dashboard_order = Rc::new(RefCell::new(Vec::<store::FavoriteRef>::new()));
    let dashboard_model = Rc::new(VecModel::<TrackItem>::default());
    let queue_model = Rc::new(VecModel::<TrackItem>::default());
    window.set_dashboard_list(ModelRc::from(dashboard_model.clone()));
    window.set_queue_preview(ModelRc::from(queue_model.clone()));

    let model = Rc::new(VecModel::<TrackItem>::default());
    // Что ждёт выбора плейлиста в диалоге «Добавить в…».
    let pending_add = Rc::new(RefCell::new(None::<Pending>));
    let pl_model = Rc::new(VecModel::<PlaylistItem>::default());
    let sc_model = Rc::new(VecModel::<ScItem>::default());
    let recent_model = Rc::new(VecModel::<RecentItem>::default());
    window.set_track_list(ModelRc::from(model.clone()));
    window.set_playlist_list(ModelRc::from(pl_model.clone()));
    window.set_sc_list(ModelRc::from(sc_model.clone()));
    window.set_recent_list(ModelRc::from(recent_model.clone()));
    refresh_sc_history(&window, &lib.borrow());

    enum SaveRequest {
        Snapshot(Library),
        Flush(std::sync::mpsc::Sender<()>),
    }
    let (save_tx, save_rx) = std::sync::mpsc::channel::<SaveRequest>();
    std::thread::Builder::new().name("echo-save".into()).spawn(move || {
        while let Ok(request) = save_rx.recv() {
            let mut snapshot = None;
            let mut acknowledgements = Vec::new();
            let mut collect = |request| match request {
                SaveRequest::Snapshot(library) => snapshot = Some(library),
                SaveRequest::Flush(reply) => acknowledgements.push(reply),
            };
            collect(request);
            for request in save_rx.try_iter() { collect(request); }
            if let Some(library) = snapshot { library.save(); }
            for reply in acknowledgements { let _ = reply.send(()); }
        }
    }).expect("save worker");
    let persist: Rc<dyn Fn()> = {
        let lib = lib.clone();
        let save_tx = save_tx.clone();
        Rc::new(move || { let _ = save_tx.send(SaveRequest::Snapshot(lib.borrow().clone())); })
    };

    let (covers, jobs) = std::sync::mpsc::channel::<(u64, String)>();
    let (ready, images) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut done = BTreeSet::new();
        for (id, url) in jobs {
            if !done.contains(&id) && fetch_cover(id, &url).is_some() {
                done.insert(id);
                let _ = ready.send(id);
            }
        }
    });
    let view_revision = Rc::new(std::cell::Cell::new(0u64));
    let refresh: Rc<dyn Fn()> = {
        let revision = view_revision.clone();
        let covers = covers.clone();
        let lib = lib.clone();
        let page = page.clone();
        let selected = selected.clone();
        let view = view.clone();
        let sc_favorite_view = sc_favorite_view.clone();
        let row_order = row_order.clone();
        let model = model.clone();
        let pl_model = pl_model.clone();
        let dashboard_order = dashboard_order.clone();
        let dashboard_model = dashboard_model.clone();
        let window = window.as_weak();
        Rc::new(move || {
            revision.set(revision.get().wrapping_add(1));
            let current_page = *page.borrow();
            let Some(ui) = window.upgrade() else { return };
            if ui.get_page() != current_page.id() { ui.set_query("".into()); }
            let q = ui.get_query().trim().to_lowercase();
            let matches_query = |title: &str| q.is_empty() || title.to_lowercase().contains(&q);
            {
                let l = lib.borrow();
                ui.set_dashboard_history(!l.listening_history.is_empty());
                let order: Vec<_> = if l.listening_history.is_empty() {
                    l.ordered_favorites().into_iter().take(8).collect()
                } else {
                    l.listening_history.iter().take(8).cloned().collect()
                };
                let rows: Vec<_> = order.iter().enumerate().filter_map(|(i, entry)| {
                    let (title, duration, artwork) = match entry {
                        store::FavoriteRef::Local(path) => (track_title(path), probe_duration(path).map(format_time).unwrap_or_default(), local_cover(path)),
                        store::FavoriteRef::SoundCloud(id) => {
                            let e = l.soundcloud.iter().find(|e| e.id == *id)?;
                            (e.label(), e.duration_label(), cached_cover(*id))
                        }
                    };
                    Some(TrackItem { index: i as i32, title: title.into(), duration: duration.into(),
                        artwork: artwork.clone().unwrap_or_default(), has_artwork: artwork.is_some(),
                        ..Default::default() })
                }).collect();
                *dashboard_order.borrow_mut() = order;
                dashboard_model.set_vec(rows);
            }
            let mut visible_order = Vec::new();
            let (paths, items, sc_entries): (Vec<PathBuf>, Vec<TrackItem>, Vec<store::ScEntry>) = {
                let l = lib.borrow();
                let favorites: std::collections::HashSet<_> = l.favorites.iter().cloned().collect();
                let cloud: std::collections::HashMap<_, _> = l.soundcloud.iter().map(|e| (e.id, e)).collect();
                if matches!(current_page, Page::Favorites | Page::Playlist(_)) {
                    // Единый порядок: локальные и SoundCloud вперемешку.
                    let order = match current_page {
                        Page::Playlist(i) => l.playlists[i].entries(),
                        _ => l.ordered_favorites(),
                    };
                    let liked = l.sc_favorite_ids();
                    let mut local_paths = Vec::new();
                    let mut stream_entries = Vec::new();
                    let mut rows = Vec::new();
                    for item in order {
                        match item {
                            store::FavoriteRef::Local(path) => {
                                if !matches_query(&track_title(&path)) { continue; }
                                let artwork = local_cover(&path);
                                visible_order.push(store::FavoriteRef::Local(path.clone()));
                                let idx = rows.len();
                                local_paths.push(path.clone());
                                rows.push(TrackItem {
                                    index: idx as i32,
                                    title: track_title(&path).into(),
                                    duration: probe_duration(&path)
                                        .map(format_time)
                                        .unwrap_or_else(|| "--:--".to_string())
                                        .into(),
                                    favorite: favorites.contains(&path),
                                    selected: selected.borrow().contains(&(local_paths.len()-1)),
                                    is_stream: false,
                                    has_artwork: artwork.is_some(), artwork: artwork.unwrap_or_default(),
                                });
                            }
                            store::FavoriteRef::SoundCloud(id) => {
                                let Some(entry) = cloud.get(&id).copied() else { continue };
                                if !matches_query(&entry.label()) { continue; }
                                visible_order.push(store::FavoriteRef::SoundCloud(id));
                                let idx = rows.len();
                                stream_entries.push(entry.clone());
                                let artwork = cached_cover(id);
                                if artwork.is_none() {
                                    if let Some(url) = &entry.artwork { let _ = covers.send((id, url.clone())); }
                                }
                                rows.push(TrackItem {
                                    index: idx as i32,
                                    title: entry.label().into(),
                                    duration: entry.duration_label().into(),
                                    favorite: liked.contains(&id),
                                    selected: false,
                                    is_stream: true,
                                    has_artwork: artwork.is_some(), artwork: artwork.unwrap_or_default(),
                                });
                            }
                        }
                    }
                    (local_paths, rows, stream_entries)
                } else {
                    let mut paths = view_paths(&l, current_page);
                    if !q.is_empty() { paths.retain(|p| matches_query(&track_title(p))); }
                    let sel = selected.borrow();
                    let items = paths
                        .iter()
                        .enumerate()
                        .map(|(i, p)| {
                            let artwork = local_cover(p);
                            TrackItem {
                            index: i as i32,
                            title: track_title(p).into(),
                            duration: probe_duration(p)
                                .map(format_time)
                                .unwrap_or_else(|| "--:--".to_string())
                                .into(),
                            favorite: favorites.contains(p),
                            selected: sel.contains(&i),
                            is_stream: false,
                            has_artwork: artwork.is_some(), artwork: artwork.unwrap_or_default(),
                        }})
                        .collect();
                    (paths, items, Vec::new())
                }
            };
            // Единый порядок строк «Избранного»: как хранится в библиотеке.
            *row_order.borrow_mut() = visible_order;
            selected.borrow_mut().retain(|i| *i < paths.len());
            *sc_favorite_view.borrow_mut() = sc_entries.clone();
            hls::prepare(sc_entries.iter().take(4).map(|e| e.id).collect());
            let track_count = items.len();

            let (playlists, open_name): (Vec<PlaylistItem>, String) = {
                let l = lib.borrow();
                let items = l
                    .playlists
                    .iter()
                    .enumerate()
                    .filter(|(_, p)| current_page != Page::Playlists || matches_query(&p.name))
                    .map(|(i, p)| {
                        let cover = p.cover.as_deref().and_then(media_cache::picture).unwrap_or_default();
                        let previews: Vec<Image> = if current_page == Page::Playlists && p.cover.is_none() {
                            p.entries().iter().take(4).filter_map(|entry| match entry {
                                store::FavoriteRef::SoundCloud(id) => cached_cover(*id),
                                store::FavoriteRef::Local(path) => local_cover(path),
                            }).take(4).collect()
                        } else { Vec::new() };
                        PlaylistItem {
                            index: i as i32,
                            name: p.name.as_str().into(),
                            count: p.entries().len() as i32,
                            cover,
                            has_cover: p.cover.as_deref().is_some_and(|path| path.is_file()),
                            preview_a: previews.first().cloned().unwrap_or_default(),
                            preview_b: previews.get(1).cloned().unwrap_or_default(),
                            preview_c: previews.get(2).cloned().unwrap_or_default(),
                            preview_d: previews.get(3).cloned().unwrap_or_default(),
                            preview_count: previews.len() as i32,
                        }
                    })
                    .collect();
                let name = match current_page {
                    Page::Playlist(i) => l.playlists.get(i).map(|p| p.name.clone()).unwrap_or_default(),
                    _ => String::new(),
                };
                (items, name)
            };

            let selected_count = selected.borrow().len();
            *view.borrow_mut() = paths.clone();
            model.set_vec(items);
            pl_model.set_vec(playlists);

            if let Some(w) = window.upgrade() {
                w.set_track_count(track_count as i32);
                w.set_selected_count(selected_count as i32);
                w.set_page(current_page.id().into());
                w.set_open_playlist_name(open_name.clone().into());
                w.set_open_playlist_at(match current_page {
                    Page::Playlist(i) => i as i32,
                    _ => -1,
                });
                let (title, hint) = match current_page {
                    Page::Home => ("Моя очередь", "Добавь треки — они появятся здесь списком"),
                    Page::Dashboard => ("Главная", ""),
                    Page::Favorites => ("♥ Избранное", "Отмечай треки сердечком — они соберутся здесь"),
                    Page::Playlists => ("Плейлисты", PAGE_HINT_EMPTY),
                    Page::Playlist(_) => (
                        open_name.as_str(),
                        "Пусто — открой очередь, отметь треки и в их меню ⋮ выбери «Добавить в плейлист»",
                    ),
                    Page::Local => ("▱ Локальные файлы", "Все треки, скопированные в библиотеку RR"),
                    Page::SoundCloud => ("☁ SoundCloud", ""),
                };
                w.set_page_title(title.into());
                w.set_empty_hint(if q.is_empty() { hint } else { "Ничего не найдено" }.into());
            }
        })
    };

    // Обновить список «недавних» в окне создания плейлиста.
    let refresh_recent: Rc<dyn Fn()> = {
        let lib = lib.clone();
        let recent_model = recent_model.clone();
        let create_tracks = create_tracks.clone();
        Rc::new(move || {
            let l = lib.borrow();
            let recent = l.recent_tracks(40);
            let chosen = create_tracks.borrow();
            let items: Vec<RecentItem> = recent
                .iter()
                .enumerate()
                .map(|(i, p)| RecentItem {
                    index: i as i32,
                    title: track_title(p).into(),
                    chosen: chosen.contains(&i),
                })
                .collect();
            recent_model.set_vec(items);
        })
    };

    // ── Импорт в библиотеку ──────────────────────────────────────────────
    // Файл копируется в `%APPDATA%\Echo\tracks`, поэтому удаление оригинала
    // ничего не ломает.
    let import_one: Rc<dyn Fn(&Path) -> Option<PathBuf>> = {
        Rc::new(move |src: &Path| {
            if !src.is_file() || !audio::is_audio(src) {
                return None;
            }
            store::import_track(src)
        })
    };

    let add_paths: Rc<dyn Fn(Vec<PathBuf>) -> usize> = {
        let engine = engine.clone();
        let lib = lib.clone();
        let refresh = refresh.clone();
        let persist = persist.clone();
        let import_one = import_one.clone();
        Rc::new(move |paths: Vec<PathBuf>| {
            let was_empty = lib.borrow().queue.is_empty();
            let mut added = Vec::new();
            for src in paths {
                let Some(copied) = import_one(&src) else { continue };
                let mut l = lib.borrow_mut();
                if !l.queue.contains(&copied) {
                    l.queue.push(copied.clone());
                    added.push(copied);
                }
            }
            if added.is_empty() {
                return 0;
            }
            let queue = lib.borrow().queue.clone();
            engine.send(AudioCmd::Queue(queue));
            refresh();
            persist();
            if was_empty {
                engine.send(AudioCmd::Play(added[0].clone()));
            }
            added.len()
        })
    };

    window.on_add_music({
        let add_paths = add_paths.clone();
        let import_one = import_one.clone();
        let page = page.clone();
        let lib = lib.clone();
        let engine = engine.clone();
        let refresh = refresh.clone();
        let persist = persist.clone();
        let window = window.as_weak();
        move || {
            let target = match *page.borrow() {
                Page::Playlist(i) => {
                    let l = lib.borrow();
                    let Some(playlist) = l.playlists.get(i) else { return };
                    Some((i, playlist.name.clone()))
                }
                _ => None,
            };
            let Some(files) = FileDialog::new()
                .add_filter("Музыка", audio::SUPPORTED)
                .set_title("Добавить музыку")
                .pick_files()
            else {
                return;
            };
            if files.is_empty() {
                return;
            }
            let n = if let Some((i, ref name)) = target {
                if *page.borrow() != Page::Playlist(i)
                    || lib.borrow().playlists.get(i).map(|p| &p.name) != Some(name)
                {
                    return;
                }
                let imported: Vec<PathBuf> = files.iter().filter_map(|file| import_one(file)).collect();
                let (added, first_added, was_empty) = {
                    let mut l = lib.borrow_mut();
                    let was_empty = l.queue.is_empty();
                    let mut first_added = None;
                    for path in &imported {
                        if !l.queue.contains(path) {
                            l.queue.push(path.clone());
                            if first_added.is_none() {
                                first_added = Some(path.clone());
                            }
                        }
                    }
                    let added = l.add_playlist_tracks(i, imported).unwrap_or(0);
                    (added, first_added, was_empty)
                };
                let queue_changed = first_added.is_some();
                if queue_changed {
                    engine.send(AudioCmd::Queue(lib.borrow().queue.clone()));
                }
                if was_empty {
                    if let Some(path) = first_added {
                        engine.send(AudioCmd::Play(path));
                    }
                }
                if added > 0 || queue_changed {
                    persist();
                    refresh();
                }
                added
            } else {
                add_paths(files)
            };
            if let Some(w) = window.upgrade() {
                w.set_status(if target.is_some() {
                    format!("В плейлист добавлено: {n}")
                } else {
                    format!("Скопировано в библиотеку: {n}")
                }.into());
            }
        }
    });

    {
    let pending_add = pending_add.clone();
    window.on_add_link({
        let add_paths = add_paths.clone();
        let pending_add = pending_add.clone();
        let pending_link_history = pending_link_history.clone();
        let window = window.as_weak();
        move |input| {
            let input = input.trim().to_string();
            if input.is_empty() {
                return;
            }
            let Some(w) = window.upgrade() else { return };

            if w.get_sc_busy() { return; }
            if soundcloud::track_link(&input).is_some() {
                if w.get_page() == "soundcloud" {
                    *pending_link_history.borrow_mut() = Some(input.clone());
                }
                pending_add.borrow_mut().take();
                w.set_sc_busy(true);
                w.set_sc_status("Открываю трек…".into());
                // Загрузка идёт в отдельном потоке, UI не должен замерзать.
                let cmd_tx = SC_CMD.with(|c| c.borrow().clone());
                let _ = cmd_tx.send(ScCmd::ByLink(input));
                return;
            }

            let path = PathBuf::from(&input);
            if path.is_file() {
                if !audio::is_audio(&path) {
                    w.set_status("Это не аудиофайл".into());
                    return;
                }
                let n = add_paths(vec![path]);
                w.set_status(if n == 0 { "Уже в библиотеке".into() } else { format!("Добавлено: {n}") }.into());
            } else if path.is_dir() {
                let mut found = Vec::new();
                collect_audio(&path, &mut found, 0);
                let n = add_paths(found);
                w.set_status(format!("Из папки добавлено: {n}").into());
            } else {
                w.set_sc_status("Вставьте ссылку на трек SoundCloud".into());
                return;
            }
            w.set_link_input("".into());
        }
    });

    // ── Навигация ────────────────────────────────────────────────────────────
    window.on_toggle_wave({
        let wave = wave.clone();
        let lib = lib.clone();
        let engine = engine.clone();
        let window = window.as_weak();
        move || {
            let Some(w) = window.upgrade() else { return };
            let mut wave = wave.borrow_mut();
            if wave.active {
                wave.stop();
                engine.send(AudioCmd::ClearWave);
                w.set_wave_active(false);
                w.set_wave_status("Волна остановлена".into());
                return;
            }
            let library = lib.borrow();
            let seeds = wave_seeds(&library);
            let mut blocked = wave_blocked(&library);
            blocked.extend(library.wave_heard.iter().copied());
            let mut source_pool: Vec<_> = library.wave_sources.iter().filter(|s| s.enabled)
                .flat_map(|s| s.tracks.iter()).filter(|t| !t.permalink.is_empty() && !blocked.contains(&t.id))
                .map(|t| soundcloud::ScTrack { id: t.id, title: t.title.clone(),
                    artist: t.artist.clone(), duration_ms: t.duration_ms,
                    permalink: t.permalink.clone(), artwork: t.artwork.clone() }).collect();
            drop(library);
            if seeds.is_empty() && source_pool.is_empty() {
                w.set_wave_status("Нет новых треков. Добавь источники или сбрось историю волны".into());
                return;
            }
            wave.active = true;
            wave.seeds = seeds;
            wave.seen = blocked;
            fastrand::shuffle(&mut source_pool);
            wave.source_pool = source_pool;
            w.set_wave_active(true);
            w.set_wave_status("Подбираю треки…".into());
            feed_source_wave(&mut wave, &engine);
            request_wave(&mut wave);
        }
    });

    window.on_wave_history_reset({
        let lib = lib.clone();
        let persist = persist.clone();
        let window = window.as_weak();
        move || {
            lib.borrow_mut().wave_heard.clear();
            persist();
            if let Some(w) = window.upgrade() {
                w.set_wave_source_status("История волны сброшена".into());
            }
        }
    });

    window.on_wave_source_add({
        let pending = source_pending.clone();
        let attempts = source_attempts.clone();
        let lib = lib.clone();
        let window = window.as_weak();
        move |link| {
            let Some(w) = window.upgrade() else { return };
            let Some(url) = soundcloud::track_link(link.trim()) else {
                w.set_wave_source_status("Вставь ссылку на публичный плейлист SoundCloud".into()); return;
            };
            if lib.borrow().wave_sources.iter().any(|s| s.url == url) {
                w.set_wave_source_status("Этот плейлист уже добавлен".into()); return;
            }
            if lib.borrow().wave_sources.len() >= 50 {
                w.set_wave_source_status("Можно добавить до 50 источников".into()); return;
            }
            w.set_wave_source_status("Загружаю плейлист…".into());
            schedule_source(&url, &pending, &attempts);
        }
    });
    window.on_wave_source_toggle({
        let lib = lib.clone(); let rows = wave_sources.clone(); let persist = persist.clone();
        let wave = wave.clone(); let engine = engine.clone(); let window = window.as_weak();
        move |index| {
            let mut l = lib.borrow_mut();
            let Some(source) = l.wave_sources.get_mut(index.max(0) as usize) else { return };
            source.enabled = !source.enabled;
            rows.set_vec(wave_source_rows(&l));
            drop(l);
            if wave.borrow().active {
                wave.borrow_mut().stop(); engine.send(AudioCmd::ClearWave);
                if let Some(w) = window.upgrade() { w.set_wave_active(false); w.set_wave_status("Волна остановлена после изменения источников".into()); }
            }
            persist();
        }
    });
    window.on_wave_source_remove({
        let lib = lib.clone(); let rows = wave_sources.clone(); let persist = persist.clone();
        let pending = source_pending.clone(); let wave = wave.clone(); let engine = engine.clone();
        let window = window.as_weak();
        move |index| {
            let mut l = lib.borrow_mut();
            let i = index.max(0) as usize;
            if i >= l.wave_sources.len() { return; }
            let source = l.wave_sources.remove(i);
            l.wave_excluded.extend(source.tracks.iter().map(|t| t.id));
            l.wave_excluded.sort_unstable();
            l.wave_excluded.dedup();
            pending.borrow_mut().remove(&source.url);
            rows.set_vec(wave_source_rows(&l));
            drop(l);
            if wave.borrow().active {
                wave.borrow_mut().stop(); engine.send(AudioCmd::ClearWave);
                if let Some(w) = window.upgrade() { w.set_wave_active(false); w.set_wave_status("Волна остановлена после изменения источников".into()); }
            }
            persist();
            if let Some(w) = window.upgrade() { w.set_wave_source_status("Источник удалён".into()); }
        }
    });
    window.on_wave_source_refresh({
        let lib = lib.clone(); let pending = source_pending.clone(); let attempts = source_attempts.clone();
        let window = window.as_weak();
        move |index| {
            let Some(url) = lib.borrow().wave_sources.get(index.max(0) as usize).map(|s| s.url.clone()) else { return };
            schedule_source(&url, &pending, &attempts);
            if let Some(w) = window.upgrade() { w.set_wave_source_status("Обновляю плейлист…".into()); }
        }
    });

    window.on_nav({
        let page = page.clone();
        let selected = selected.clone();
        let refresh = refresh.clone();
        move |section| {
            *page.borrow_mut() = match section.as_str() {
                "favorites" => Page::Favorites,
                "dashboard" => Page::Dashboard,
                "playlists" => Page::Playlists,
                "local" => Page::Local,
                "soundcloud" => Page::SoundCloud,
                _ => Page::Home,
            };
            selected.borrow_mut().clear();
            refresh();
        }
    });

    window.on_open_playlist({
        let page = page.clone();
        let lib = lib.clone();
        let selected = selected.clone();
        let refresh = refresh.clone();
        move |index| {
            let Ok(index) = usize::try_from(index) else { return };
            if index >= lib.borrow().playlists.len() { return; }
            *page.borrow_mut() = Page::Playlist(index);
            selected.borrow_mut().clear();
            refresh();
        }
    });

    // Сердечко в нижнем плеере: пометить текущий трек избранным.
    window.on_toggle_current_favorite({
        let lib = lib.clone();
        let page = page.clone();
        let engine = engine.clone();
        let refresh = refresh.clone();
        let persist = persist.clone();
        let window = window.as_weak();
        move || {
            // Локальный текущий трек.
            let current = engine.state.lock().ok().and_then(|s| s.track.clone());
            if let Some(path) = current {
                let now = {
                    let mut l = lib.borrow_mut();
                    l.toggle_local_favorite(path.clone())
                };
                persist();
                if let Some(w) = window.upgrade() {
                    w.set_current_favorite(now);
                    w.set_status(format!("Избранное: {}", track_title(&path)).into());
                }
                refresh();
                return;
            }
            // Сетевой трек SoundCloud.
            let (stream_id, label) = {
                let Ok(s) = engine.state.lock() else { return };
                (s.stream_id, s.stream_label.clone())
            };
            let (Some(id), Some(label)) = (stream_id, label) else { return };
            let added = {
                let mut l = lib.borrow_mut();
                l.toggle_sc_favorite_by_id(id)
            };
            persist();
            if let Some(w) = window.upgrade() {
                w.set_current_favorite(added);
                w.set_status(
                    if added {
                        format!("В избранном: {label}")
                    } else {
                        format!("Убрано из избранного: {label}")
                    }
                    .into(),
                );
            }
            let _ = &page;
            refresh();
        }
    });


    window.on_play_playlist({
        let window = window.as_weak();
        let page = page.clone();
        let lib = lib.clone();
        let selected = selected.clone();
        let refresh = refresh.clone();
        move |index| {
            let Ok(index) = usize::try_from(index) else { return };
            if index >= lib.borrow().playlists.len() { return; }
            *page.borrow_mut() = Page::Playlist(index);
            selected.borrow_mut().clear();
            refresh();
            if let Some(w) = window.upgrade() { w.invoke_play_first(); }
        }
    });

    window.on_play_first({
        let rows = row_order.clone();
        let engine = engine.clone();
        let lib = lib.clone();
        let page = page.clone();
        let selected = selected.clone();
        let refresh = refresh.clone();
        let window = window.as_weak();
        move || {
            if let Some(cmd) = start_rows(&rows.borrow(), &lib.borrow(), 0) {
                engine.send(cmd);
                return;
            }
            let first = {
                let l = lib.borrow();
                match *page.borrow() {
                    Page::Playlist(pi) => l.playlists.get(pi).and_then(|p| p.tracks.first().cloned()),
                    Page::Favorites => l.ordered_favorites().into_iter().find_map(|r| match r {
                        store::FavoriteRef::Local(p) => Some(p),
                        store::FavoriteRef::SoundCloud(_) => None,
                    }),
                    _ => l.queue.first().cloned(),
                }
            };
            let Some(path) = first else {
                if let Some(w) = window.upgrade() {
                    w.set_status("В плейлисте пока нет треков".into());
                }
                return;
            };
            selected.borrow_mut().clear();
            refresh();
            engine.send(AudioCmd::Play(path));
        }
    });

    // ── Три точки ────────────────────────────────────────────────────────────
    window.on_row_menu_toggle({
        let window = window.as_weak();
        move |index| {
            if let Some(w) = window.upgrade() {
                let current = w.get_menu_row();
                w.set_menu_row(if current == index { -1 } else { index });
            }
        }
    });
    window.on_row_menu_close({
        let window = window.as_weak();
        move || {
            if let Some(w) = window.upgrade() {
                w.set_menu_row(-1);
            }
        }
    });

    window.on_row_enqueue({
        let engine = engine.clone();
        let lib = lib.clone();
        let view = view.clone();
        let rows = row_order.clone();
        let window = window.as_weak();
        move |index| {
            let Ok(i) = usize::try_from(index) else { return };
            let entry = rows.borrow().get(i).cloned()
                .or_else(|| view.borrow().get(i).cloned().map(store::FavoriteRef::Local));
            let Some(item) = entry.as_ref().and_then(|e| queue_item(e, &lib.borrow())) else { return };
            engine.send(AudioCmd::Enqueue(item));
            if let Some(w) = window.upgrade() {
                w.set_menu_row(-1);
                if !w.get_player_panel_visible() {
                    w.set_player_panel_visible(true);
                    w.invoke_player_panel_changed(true);
                }
                w.set_status("Добавлено в очередь".into());
            }
        }
    });

    window.on_sc_enqueue({
        let engine = engine.clone();
        let results = sc_results.clone();
        let window = window.as_weak();
        move |index| {
            let Some(t) = results.borrow().get(index.max(0) as usize).cloned() else { return };
            engine.send(AudioCmd::Enqueue(audio::Item::Cloud(audio::StreamRequest::from_track(&t))));
            if let Some(w) = window.upgrade() {
                if !w.get_player_panel_visible() {
                    w.set_player_panel_visible(true);
                    w.invoke_player_panel_changed(true);
                }
                w.set_sc_status("Добавлено в очередь".into());
            }
        }
    });

    window.on_row_add_to_playlist({
        let lib = lib.clone();
        let view = view.clone();
        let selected = selected.clone();
        let row_order = row_order.clone();
        let refresh = refresh.clone();
        let window = window.as_weak();
        let pending_add = pending_add.clone();
        move |index| {
            let Ok(index) = usize::try_from(index) else { return };
            // В «Избранном» строки идут единым порядком (`row_order`), и локальный
            // путь нужно брать оттуда, а не по индексу `view`.
            let order_ref = row_order.borrow().get(index).cloned();
            if let Some(store::FavoriteRef::SoundCloud(id)) = &order_ref {
                let Some(w) = window.upgrade() else { return };
                w.set_menu_row(-1);
                if lib.borrow().playlists.is_empty() {
                    w.set_status("Сначала создай плейлист".into());
                    return;
                }
                *pending_add.borrow_mut() = Some(Pending::Stream(*id));
                w.set_pick_title("Добавить трек SoundCloud в плейлист".into());
                w.set_pick_open(true);
                return;
            }
            let paths = {
                let view = view.borrow();
                let selected = selected.borrow();
                let local_index = match &order_ref {
                    Some(store::FavoriteRef::Local(path)) => view.iter().position(|p| p == path),
                    _ => Some(index),
                };
                if local_index.is_some_and(|i| selected.contains(&i)) {
                    selected.iter().filter_map(|i| view.get(*i).cloned()).collect::<Vec<_>>()
                } else if let Some(store::FavoriteRef::Local(p)) = order_ref {
                    vec![p]
                } else {
                    view.get(index).cloned().into_iter().collect::<Vec<_>>()
                }
            };
            if paths.is_empty() { return; }
            let Some(w) = window.upgrade() else { return };
            w.set_menu_row(-1);

            let names: Vec<String> = lib.borrow().playlists.iter().map(|p| p.name.clone()).collect();
            if names.is_empty() {
                w.set_status("Плейлистов нет — создай их в разделе «Плейлисты»".into());
                return;
            }
            if names.len() == 1 {
                let added = lib.borrow_mut().add_playlist_tracks(0, paths).unwrap_or(0);
                lib.borrow().save();
                w.set_status(format!("В «{}» добавлено: {added}", names[0]).into());
                refresh();
                return;
            }
            let title = if paths.len() == 1 {
                format!("Добавить «{}» в:", track_title(&paths[0]))
            } else {
                format!("Добавить выбранные треки ({}) в:", paths.len())
            };
            *pending_add.borrow_mut() = Some(Pending::Files(paths));
            w.set_pick_title(title.into());
            w.set_pick_open(true);
        }
    });

    window.on_pick_playlist_close({
        let window = window.as_weak();
        let pending_add = pending_add.clone();
        move || {
            pending_add.borrow_mut().take();
            if let Some(w) = window.upgrade() {
                w.set_pick_open(false);
            }
        }
    });

    window.on_pick_playlist_choose({
        let lib = lib.clone();
        let window = window.as_weak();
        let pending_add = pending_add.clone();
        let refresh = refresh.clone();
        move |index| {
            let Some(paths) = pending_add.borrow_mut().take() else { return };
            let Ok(i) = usize::try_from(index) else { return };
            let (name, added) = {
                let mut l = lib.borrow_mut();
                let Some(name) = l.playlists.get(i).map(|p| p.name.clone()) else { return };
                let added = match paths {
                    Pending::Search(entry) => l.add_search_track(i, entry),
                    Pending::Files(files) => l.add_playlist_tracks(i, files).unwrap_or(0),
                    Pending::Stream(id) => l.playlists[i].add_stream(id),
                    Pending::Playlist(pl) => pl.tracks.iter().map(|t| l.playlists[i].add_stream(t.id)).sum(),
                };
                (name, added)
            };
            lib.borrow().save();
            if let Some(w) = window.upgrade() {
                w.set_pick_open(false);
                let message = format!("В «{name}» добавлено: {added}");
                if w.get_page() == "soundcloud" { w.set_sc_status(message.clone().into()); }
                w.set_status(message.into());
            }
            refresh();
        }
    });

    window.on_row_delete({
        let lib = lib.clone();
        let page = page.clone();
        let view = view.clone();
        let sc_favorite_view = sc_favorite_view.clone();
        let sc_results = sc_results.clone();
        let sc_chosen = sc_chosen.clone();
        let sc_model = sc_model.clone();
        let selected = selected.clone();
        let refresh = refresh.clone();
        let persist = persist.clone();
        let engine = engine.clone();
        let row_order = row_order.clone();
        let window = window.as_weak();
        move |index| {
            let Ok(idx) = usize::try_from(index) else { return };
            let order_ref = row_order.borrow().get(idx).cloned();
            let is_stream_row = order_ref
                .as_ref()
                .map(|r| matches!(r, store::FavoriteRef::SoundCloud(_)))
                .unwrap_or_else(|| idx >= view.borrow().len());
            if is_stream_row {
                let entry = match order_ref {
                    Some(store::FavoriteRef::SoundCloud(id)) => {
                        lib.borrow().soundcloud.iter().find(|e| e.id == id).cloned()
                    }
                    _ => {
                        let local_count = view.borrow().len();
                        sc_favorite_view.borrow().get(idx - local_count).cloned()
                    }
                };
                let Some(entry) = entry else { return };
                if let Page::Playlist(i) = *page.borrow() {
                    let mut l = lib.borrow_mut();
                    let pl = &mut l.playlists[i];
                    pl.streams.retain(|id| *id != entry.id);
                    pl.order = pl.entries();
                    drop(l);
                    if let Some(w) = window.upgrade() { w.set_menu_row(-1); }
                    persist();
                    refresh();
                    return;
                }
                lib.borrow_mut().remove_sc_favorite(entry.id);
                let saved_ids = lib.borrow().sc_favorite_ids();
                sc_model.set_vec(sc_items(&sc_results.borrow(), &sc_chosen.borrow(), &saved_ids));
                selected.borrow_mut().clear();
                refresh();
                persist();
                if let Some(w) = window.upgrade() {
                    w.set_menu_row(-1);
                    w.set_status(format!("Убрано из избранного: {}", entry.label()).into());
                }
                return;
            }
            let path = match &order_ref {
                Some(store::FavoriteRef::Local(p)) => p.clone(),
                _ => match view.borrow().get(idx).cloned() {
                    Some(p) => p,
                    None => return,
                },
            };
            let current = *page.borrow();
            {
                let mut l = lib.borrow_mut();
                match current {
                    Page::Playlist(pi) => {
                        let Some(local_index) = l.playlists.get(pi).and_then(|pl| pl.tracks.iter().position(|p| p == &path)) else { return };
                        l.remove_playlist_track(pi, local_index);
                    }
                    Page::Favorites => {
                        l.favorites.retain(|p| p != &path);
                        l.favorite_order.retain(|item| item != &store::FavoriteRef::Local(path.clone()));
                    }
                    _ => {
                        l.queue.retain(|p| p != &path);
                        l.favorites.retain(|p| p != &path);
                        for pl in &mut l.playlists {
                            pl.tracks.retain(|p| p != &path);
                        }
                    }
                }
            }
            selected.borrow_mut().clear();
            if !matches!(current, Page::Playlist(_)) {
                let queue = lib.borrow().queue.clone();
                engine.send(AudioCmd::Queue(queue));
            }
            refresh();
            persist();
            if let Some(w) = window.upgrade() {
                w.set_menu_row(-1);
                w.set_status(format!("Удалено: {}", track_title(&path)).into());
            }
        }
    });

    // ── Создание плейлиста ───────────────────────────────────────────────────
    window.on_open_create({
        let lib = lib.clone();
        let create_cover = create_cover.clone();
        let create_tracks = create_tracks.clone();
        let refresh_recent = refresh_recent.clone();
        let window = window.as_weak();
        move || {
            *create_cover.borrow_mut() = None;
            create_tracks.borrow_mut().clear();
            refresh_recent();
            if let Some(w) = window.upgrade() {
                w.set_create_name("".into());
                w.set_edit_playlist_open(false);
                w.set_create_has_cover(false);
                w.set_create_open(true);
            }
            let _ = &lib;
        }
    });

    window.on_close_create({
        let window = window.as_weak();
        let create_cover = create_cover.clone();
        let create_tracks = create_tracks.clone();
        move || {
            create_cover.borrow_mut().take();
            create_tracks.borrow_mut().clear();
            if let Some(w) = window.upgrade() {
                w.set_create_open(false);
            }
        }
    });

    window.on_pick_cover({
        let create_cover = create_cover.clone();
        let window = window.as_weak();
        move || {
            let Some(file) = FileDialog::new()
                .add_filter("Картинки", &["png", "jpg", "jpeg", "webp", "bmp", "gif"])
                .set_title("Обложка плейлиста")
                .pick_file()
            else {
                return;
            };
            // Копия в каталог библиотеки: удаление исходника ничего не ломает.
            let Some(copied) = store::import_cover(&file) else {
                if let Some(w) = window.upgrade() {
                    w.set_status("Не удалось прочитать картинку".into());
                }
                return;
            };
            *create_cover.borrow_mut() = Some(copied.clone());
            if let Some(w) = window.upgrade() {
                if let Some(img) = load_cover(&copied) {
                    w.set_create_cover(img);
                    w.set_create_has_cover(true);
                }
            }
        }
    });

    window.on_drop_create_cover({
        let create_cover = create_cover.clone();
        let window = window.as_weak();
        move |path| {
            let p = PathBuf::from(path.as_str());
            let Some(copied) = store::import_cover(&p) else { return };
            *create_cover.borrow_mut() = Some(copied.clone());
            if let Some(w) = window.upgrade() {
                if let Some(img) = load_cover(&copied) {
                    w.set_create_cover(img);
                    w.set_create_has_cover(true);
                }
            }
        }
    });

    window.on_recent_toggle({
        let create_tracks = create_tracks.clone();
        let refresh_recent = refresh_recent.clone();
        move |index| {
            let i = index.max(0) as usize;
            let mut set = create_tracks.borrow_mut();
            if !set.remove(&i) {
                set.insert(i);
            }
            drop(set);
            refresh_recent();
        }
    });

    window.on_create_confirm({
        let lib = lib.clone();
        let page = page.clone();
        let selected = selected.clone();
        let refresh = refresh.clone();
        let persist = persist.clone();
        let create_cover = create_cover.clone();
        let create_tracks = create_tracks.clone();
        let refresh_recent = refresh_recent.clone();
        let window = window.as_weak();
        move |name| {
            let name = name.trim().to_string();
            let Some(w) = window.upgrade() else { return };
            if name.is_empty() {
                w.set_status("Название плейлиста пустое".into());
                return;
            }
            if w.get_edit_playlist_open() {
                let index = w.get_edit_playlist_index();
                if let Ok(index) = usize::try_from(index) {
                    let cover = create_cover.borrow().clone();
                    let mut library = lib.borrow_mut();
                    if library.playlist_index(&name).is_some_and(|i| i != index) {
                        w.set_status("Название уже занято".into());
                        return;
                    }
                    if let Some(pl) = library.playlists.get_mut(index) {
                        pl.name = name.clone();
                        if cover.is_some() { pl.cover = cover; }
                        drop(library);
                        persist();
                        w.set_create_open(false);
                        w.set_edit_playlist_open(false);
                        refresh();
                        w.set_status(format!("Плейлист «{name}» изменён").into());
                    }
                }
                return;
            }
            let cover = create_cover.borrow().clone();
            let picks: Vec<usize> = {
                let mut set = create_tracks.borrow_mut();
                let v = set.iter().copied().collect();
                set.clear();
                v
            };

            let (created, new_index) = {
                let mut l = lib.borrow_mut();
                if l.playlist_index(&name).is_some() {
                    (false, l.playlist_index(&name))
                } else {
                    let tracks: Vec<PathBuf> = {
                        let recent = l.recent_tracks(40);
                        picks.iter().filter_map(|i| recent.get(*i).cloned()).collect()
                    };
                    l.playlists.push(store::Playlist { name: name.clone(), tracks, cover, streams: Vec::new(), order: vec![] });
                    (true, Some(l.playlists.len() - 1))
                }
            };

            if created {
                if let Some(i) = new_index {
                    *page.borrow_mut() = Page::Playlist(i);
                    selected.borrow_mut().clear();
                }
                persist();
                let _ = refresh_recent;
                refresh();
                w.set_create_open(false);
                w.set_status(format!("Плейлист «{name}» создан").into());
            } else {
                w.set_status(format!("Плейлист «{name}» уже есть").into());
            }
        }
    });

    window.on_delete_playlist({
        let lib = lib.clone();
        let page = page.clone();
        let selected = selected.clone();
        let refresh = refresh.clone();
        let persist = persist.clone();
        let window = window.as_weak();
        move |index| {
            let Ok(index) = usize::try_from(index) else { return };
            let Some(removed) = lib.borrow_mut().remove_playlist(index) else {
                return;
            };
            // Открытая страница могла указывать на удалённый или сдвинувшийся
            // плейлист: пересчитываем её.
            let current = *page.borrow();
            *page.borrow_mut() = page_after_playlist_removal(current, index);
            selected.borrow_mut().clear();
            refresh();
            persist();
            if let Some(w) = window.upgrade() {
                w.set_menu_row(-1);
                w.set_status(format!("Плейлист «{}» удалён", removed.name).into());
            }
        }
    });
    }

    window.on_edit_playlist({
        let create_cover = create_cover.clone();
        let lib = lib.clone();
        let window = window.as_weak();
        move |index| {
            let Ok(index) = usize::try_from(index) else { return };
            let Some(name) = lib.borrow().playlists.get(index).map(|p| p.name.clone()) else { return };
            if let Some(w) = window.upgrade() {
                create_cover.borrow_mut().take();
                w.set_create_has_cover(false);
                w.set_create_name(name.into());
                w.set_edit_playlist_open(true);
                w.set_edit_playlist_index(index as i32);
                if let Some(cover) = lib.borrow().playlists.get(index).and_then(|p| p.cover.clone()) {
                    if let Some(image) = load_cover(&cover) {
                        w.set_create_cover(image);
                        w.set_create_has_cover(true);
                    }
                }
                w.set_create_open(true);
                w.set_status("Редактирование плейлиста".into());
            }
        }
    });

    window.on_edit_delete({
        let window = window.as_weak();
        move || {
            if let Some(w) = window.upgrade() {
                let index = w.get_edit_playlist_index();
                if index >= 0 { w.invoke_delete_playlist(index); }
                w.set_create_open(false);
                w.set_edit_playlist_open(false);
            }
        }
    });

    // Выделение текущей страницы.
    let selected_paths: Rc<dyn Fn() -> Vec<PathBuf>> = {
        let selected = selected.clone();
        let view = view.clone();
        Rc::new(move || {
            let sel = selected.borrow();
            let v = view.borrow();
            sel.iter().filter_map(|i| v.get(*i).cloned()).collect()
        })
    };

    window.on_add_to_playlist({
        let lib = lib.clone();
        let selected = selected.clone();
        let selected_paths = selected_paths.clone();
        let refresh = refresh.clone();
        let persist = persist.clone();
        let window = window.as_weak();
        move |name| {
            let paths = selected_paths();
            if paths.is_empty() {
                if let Some(w) = window.upgrade() {
                    w.set_status("Сначала отметь треки (Ctrl+клик или Ctrl+A)".into());
                }
                return;
            }
            let added = {
                let mut l = lib.borrow_mut();
                let Some(i) = l.playlist_index(&name) else { return };
                l.add_playlist_tracks(i, paths).unwrap_or(0)
            };
            selected.borrow_mut().clear();
            refresh();
            persist();
            if let Some(w) = window.upgrade() {
                w.set_status(format!("В «{name}» добавлено: {added}").into());
            }
        }
    });

    // ── Клик по строке ───────────────────────────────────────────────────────
    window.on_row_clicked({
        let engine = engine.clone();
        let lib = lib.clone();
        let selected = selected.clone();
        let view = view.clone();
        let sc_favorite_view = sc_favorite_view.clone();
        let row_order = row_order.clone();
        let refresh = refresh.clone();
        let window = window.as_weak();
        move |index, ctrl| {
            let Ok(idx) = usize::try_from(index) else { return };
            if !ctrl {
                let cmd = start_rows(&row_order.borrow(), &lib.borrow(), idx);
                if let Some(cmd) = cmd {
                    engine.send(cmd);
                    if !selected.borrow().is_empty() {
                        selected.borrow_mut().clear();
                        refresh();
                    }
                    return;
                }
            }
            // В «Избранном» строки идут единым порядком; в остальных разделах —
            // как раньше (локальные, затем сетевые).
            let order_ref = row_order.borrow().get(idx).cloned();
            let is_stream_row = order_ref
                .as_ref()
                .map(|r| matches!(r, store::FavoriteRef::SoundCloud(_)))
                .unwrap_or_else(|| idx >= view.borrow().len());
            if is_stream_row {
                let entry = match order_ref {
                    Some(store::FavoriteRef::SoundCloud(id)) => {
                        lib.borrow().soundcloud.iter().find(|e| e.id == id).cloned()
                    }
                    _ => {
                        let local_count = view.borrow().len();
                        sc_favorite_view.borrow().get(idx - local_count).cloned()
                    }
                };
                let Some(entry) = entry else { return };
                if ctrl {
                    if let Some(w) = window.upgrade() {
                        w.set_status("Массовый выбор доступен только для локальных треков".into());
                    }
                    return;
                }
                engine.play_stream(audio::StreamRequest::from_entry(&entry));
                if let Some(w) = window.upgrade() {
                    if let Some(cover) = cached_cover(entry.id) {
                        w.set_now_playing_artwork(cover);
                        w.set_has_now_playing_artwork(true);
                    } else { w.set_has_now_playing_artwork(false); }
                    w.set_now_playing(entry.label().into());
                }
                if !selected.borrow().is_empty() {
                    selected.borrow_mut().clear();
                    refresh();
                }
                if let Some(w) = window.upgrade() {
                    w.set_status(format!("Играю: {}", entry.label()).into());
                }
                return;
            }
            let path = match order_ref {
                Some(store::FavoriteRef::Local(p)) => p,
                _ => match view.borrow().get(idx).cloned() {
                    Some(p) => p,
                    None => return,
                },
            };
            // Индекс в локальном `view` нужен для массового выбора.
            let local_index = view.borrow().iter().position(|p| *p == path);

            if ctrl {
                let Some(local_index) = local_index else {
                    if let Some(w) = window.upgrade() {
                        w.set_status("Массовый выбор доступен только для локальных треков".into());
                    }
                    return;
                };
                let mut sel = selected.borrow_mut();
                if !sel.remove(&local_index) {
                    sel.insert(local_index);
                }
                drop(sel);
                refresh();
                return;
            }

            let l = lib.borrow();
            let Some(target) = l.queue.iter().position(|p| *p == path) else {
                // Трек плейлиста, импортированный мимо очереди, играем отдельно,
                // не подменяя очередь страницы.
                let can_play = path.is_file() && audio::is_audio(&path);
                drop(l);
                if can_play {
                    engine.send(AudioCmd::Play(path.clone()));
                    selected.borrow_mut().clear();
                    refresh();
                    if let Some(w) = window.upgrade() {
                        w.set_status(format!("Играю: {}", track_title(&path)).into());
                    }
                } else if let Some(w) = window.upgrade() {
                    w.set_status("Файл трека не найден — добавь его заново".into());
                }
                return;
            };
            // Прямой Play убирает лишний цикл Queue -> PlayIndex при клике по строке.
            // Очередь уже хранится в движке после последнего обновления страницы.
            let _ = target;
            engine.send(AudioCmd::Play(path.clone()));
            drop(l);
            if !selected.borrow().is_empty() {
                selected.borrow_mut().clear();
                refresh();
            }
        }
    });

    window.on_select_all({
        let view = view.clone();
        let selected = selected.clone();
        let refresh = refresh.clone();
        let window = window.as_weak();
        move || {
            if let Some(w) = window.upgrade() {
                w.set_menu_row(-1);
            }
            let len = view.borrow().len();
            let mut sel = selected.borrow_mut();
            sel.clear();
            sel.extend(0..len);
            drop(sel);
            refresh();
        }
    });

    window.on_selection_clear({
        let selected = selected.clone();
        let refresh = refresh.clone();
        move || {
            selected.borrow_mut().clear();
            refresh();
        }
    });

    window.on_play_selected({
        let engine = engine.clone();
        let selected = selected.clone();
        let selected_paths = selected_paths.clone();
        let refresh = refresh.clone();
        let window = window.as_weak();
        move || {
            let chosen = selected_paths();
            if chosen.is_empty() {
                return;
            }
            engine.send(AudioCmd::Queue(chosen.clone()));
            engine.send(AudioCmd::PlayIndex(0));
            selected.borrow_mut().clear();
            refresh();
            if let Some(w) = window.upgrade() {
                w.set_status(format!("Играю выбор: {} трек(ов)", chosen.len()).into());
            }
        }
    });

    window.on_reorder_queue({
        let visible = view.clone();
        let lib = lib.clone();
        let engine = engine.clone();
        let refresh = refresh.clone();
        let persist = persist.clone();
        move |from, to| {
            let rows = visible.borrow();
            if rows.is_empty() || from < 0 { return; }
            let Some(source) = rows.get(from as usize) else { return };
            let target = &rows[to.clamp(0, rows.len() as i32 - 1) as usize];
            let mut l = lib.borrow_mut();
            let Some(from) = l.queue.iter().position(|p| p == source) else { return };
            let Some(to) = l.queue.iter().position(|p| p == target) else { return };
            if from == to { return; }
            let item = l.queue.remove(from);
            l.queue.insert(to, item);
            engine.send(AudioCmd::Queue(l.queue.clone()));
            drop(l);
            drop(rows);
            persist();
            refresh();
        }
    });

    window.on_reorder_playlist({
        let page = page.clone();
        let visible = row_order.clone();
        let lib = lib.clone();
        let refresh = refresh.clone();
        let persist = persist.clone();
        move |from, to| {
            let Page::Playlist(index) = *page.borrow() else { return };
            let rows = visible.borrow();
            if rows.is_empty() || from < 0 { return; }
            let Some(source) = rows.get(from as usize) else { return };
            let target = &rows[to.clamp(0, rows.len() as i32 - 1) as usize];
            let mut l = lib.borrow_mut();
            let Some(playlist) = l.playlists.get_mut(index) else { return };
            let mut order = playlist.entries();
            let Some(from) = order.iter().position(|r| r == source) else { return };
            let Some(to) = order.iter().position(|r| r == target) else { return };
            if from == to { return; }
            let item = order.remove(from);
            order.insert(to, item);
            playlist.order = order;
            drop(l);
            drop(rows);
            persist();
            refresh();
        }
    });

    window.on_reorder_favorite({
        let visible = row_order.clone();
        let selected = selected.clone();
        let lib = lib.clone();
        let refresh = refresh.clone();
        let persist = persist.clone();
        let window = window.as_weak();
        move |from, to| {
            let Ok(from) = usize::try_from(from) else { return };
            let (from, to) = {
                let rows = visible.borrow();
                let Some(source) = rows.get(from) else { return };
                let target = &rows[to.clamp(0, rows.len() as i32 - 1) as usize];
                let order = lib.borrow().ordered_favorites();
                let Some(from) = order.iter().position(|r| r == source) else { return };
                let Some(to) = order.iter().position(|r| r == target) else { return };
                (from, to)
            };
            if !lib.borrow_mut().move_favorite(from, to) {
                return;
            }
            selected.borrow_mut().clear();
            persist();
            refresh();
            if let Some(w) = window.upgrade() {
                w.set_status(format!("Порядок избранного: {} → {}", from + 1, to + 1).into());
            }
        }
    });

    window.on_toggle_favorite({
        let lib = lib.clone();
        let view = view.clone();
        let sc_favorite_view = sc_favorite_view.clone();
        let sc_results = sc_results.clone();
        let sc_chosen = sc_chosen.clone();
        let sc_model = sc_model.clone();
        let refresh = refresh.clone();
        let persist = persist.clone();
        let row_order = row_order.clone();
        let window = window.as_weak();
        move |index| {
            let Ok(idx) = usize::try_from(index) else { return };
            let order_ref = row_order.borrow().get(idx).cloned();
            let target = match order_ref {
                Some(store::FavoriteRef::SoundCloud(id)) => {
                    Some((store::FavoriteRef::SoundCloud(id), id))
                }
                Some(store::FavoriteRef::Local(path)) => {
                    let local_count = view.borrow().len();
                    let _ = local_count;
                    Some((store::FavoriteRef::Local(path), 0))
                }
                None => {
                    let local_count = view.borrow().len();
                    if idx >= local_count {
                        sc_favorite_view.borrow().get(idx - local_count).cloned().map(|e| {
                            let id = e.id;
                            (store::FavoriteRef::SoundCloud(id), id)
                        })
                    } else {
                        view.borrow().get(idx).cloned().map(|p| (store::FavoriteRef::Local(p), 0))
                    }
                }
            };
            let Some((reference, id)) = target else { return };
            match reference {
                store::FavoriteRef::SoundCloud(_) => {
                    // Избранная строка SoundCloud: снять сердечко — убрать из избранного.
                    let removed = !lib.borrow_mut().toggle_sc_favorite_by_id(id);
                    let saved_ids = lib.borrow().sc_favorite_ids();
                    sc_model.set_vec(sc_items(&sc_results.borrow(), &sc_chosen.borrow(), &saved_ids));
                    let label = lib
                        .borrow()
                        .soundcloud
                        .iter()
                        .find(|e| e.id == id)
                        .map(|e| e.label())
                        .unwrap_or_default();
                    refresh();
                    persist();
                    if let Some(w) = window.upgrade() {
                        w.set_status(if removed {
                            format!("Убрано из избранного: {label}").into()
                        } else {
                            format!("Уже не в избранном: {label}").into()
                        });
                    }
                }
                store::FavoriteRef::Local(path) => {
                    {
                        let mut l = lib.borrow_mut();
                        l.toggle_local_favorite(path);
                    }
                    refresh();
                    persist();
                }
            }
        }
    });

    // ── SoundCloud ───────────────────────────────────────────────────────────
    window.on_sc_toggle({
        let sc_chosen = sc_chosen.clone();
        let sc_results = sc_results.clone();
        let sc_model = sc_model.clone();
        let lib = lib.clone();
        move |index| {
            let i = index.max(0) as usize;
            {
                let mut set = sc_chosen.borrow_mut();
                if !set.remove(&i) {
                    set.insert(i);
                }
            }
            let saved_ids = lib.borrow().sc_favorite_ids();
            let items = sc_items(&sc_results.borrow(), &sc_chosen.borrow(), &saved_ids);
            sc_model.set_vec(items);
        }
    });

    window.on_sc_play({
        let sc_results = sc_results.clone();
        let engine = engine.clone();
        let window = window.as_weak();
        move |index| {
            let Some(track) = sc_results.borrow().get(index.max(0) as usize).cloned() else { return };
            let items = sc_results.borrow().iter().map(|t| audio::Item::Cloud(audio::StreamRequest::from_track(t))).collect();
            engine.send(AudioCmd::Start(items, index.max(0) as usize));
            if let Some(w) = window.upgrade() {
                w.set_now_playing(format!("{} — {}", track.artist, track.title).into());
                w.set_status(format!("Играю: {} — {}", track.artist, track.title).into());
            }
        }
    });

    // Сердечко в строке SoundCloud: сразу запоминаем трек в библиотеке.
    window.on_sc_save({
        let sc_results = sc_results.clone();
        let sc_chosen = sc_chosen.clone();
        let sc_model = sc_model.clone();
        let lib = lib.clone();
        let persist = persist.clone();
        let window = window.as_weak();
        move |index| {
            let i = index.max(0) as usize;
            let Some(t) = sc_results.borrow().get(i).cloned() else { return };
            let label = t.label();
            let added = {
                let mut l = lib.borrow_mut();
                l.toggle_sc_favorite(store::ScEntry {
                    id: t.id,
                    title: t.title.clone(),
                    artist: t.artist.clone(),
                    duration_ms: t.duration_ms,
                    permalink: t.permalink.clone(),
                    artwork: t.artwork.clone(),
                    file: None,
                })
            };
            persist();

            // Обновляем сердечки во всех видимых результатах: тот же трек
            // может встретиться дважды, а `saved` должен совпадать с библиотекой.
            let saved_ids = lib.borrow().sc_favorite_ids();
            sc_model.set_vec(sc_items(&sc_results.borrow(), &sc_chosen.borrow(), &saved_ids));

            if let Some(w) = window.upgrade() {
                w.set_sc_status(if added {
                    format!("В избранном: {label}").into()
                } else {
                    format!("Убрано из избранного: {label}").into()
                });
            }
        }
    });

    window.on_sc_search({
        let window = window.as_weak();
        let lib = lib.clone();
        let persist = persist.clone();
        move |query| {
            let query = query.trim().to_string();
            if query.is_empty() {
                return;
            }
            let Some(w) = window.upgrade() else { return };
            if w.get_sc_busy() { return; }
            if soundcloud::track_link(&query).is_some() {
                w.invoke_add_link(query.into());
                return;
            }
            lib.borrow_mut().remember_search(&query);
            persist();
            refresh_sc_history(&w, &lib.borrow());
            w.set_sc_busy(true);
            w.set_sc_status("Ищу на SoundCloud…".into());
            SC_CMD.with(|c| {
                let _ = c.borrow().send(ScCmd::Search(query));
            });
        }
    });

    window.on_sc_search_history_click({
        let window = window.as_weak();
        let lib = lib.clone();
        move |index| {
            let Ok(index) = usize::try_from(index) else { return };
            let Some(query) = lib.borrow().search_history.get(index).cloned() else { return };
            if let Some(w) = window.upgrade() {
                w.set_sc_query(query.clone().into());
                w.invoke_sc_search(query.into());
            }
        }
    });

    window.on_sc_link_history_click({
        let window = window.as_weak();
        let lib = lib.clone();
        move |index| {
            let Ok(index) = usize::try_from(index) else { return };
            let Some(url) = lib.borrow().link_history.get(index).map(|entry| entry.url.clone()) else { return };
            if let Some(w) = window.upgrade() {
                w.set_sc_link(url.clone().into());
                w.invoke_add_link(url.into());
            }
        }
    });

    window.on_sc_download({
        let sc_chosen = sc_chosen.clone();
        let sc_results = sc_results.clone();
        let window = window.as_weak();
        let engine = engine.clone();
        let lib_sc = lib.clone();
        let refresh_sc = refresh.clone();
        let persist_sc = persist.clone();
        move || {
            let Some(w) = window.upgrade() else { return };
            let chosen = sc_chosen.borrow();
            let results = sc_results.borrow();
            let picks: Vec<soundcloud::ScTrack> =
                chosen.iter().filter_map(|i| results.get(*i).cloned()).collect();
            if picks.is_empty() {
                w.set_status("Отметь треки, чтобы слушать".into());
                return;
            }
            // Инициализируем избранное старого формата до добавления записей,
            // чтобы воспроизведение само по себе не ставило сердечко.
            {
                let mut l = lib_sc.borrow_mut();
                if l.sc_favorites.is_none() {
                    l.sc_favorites = Some(l.sc_favorite_ids());
                }
                for t in &picks {
                    if l.soundcloud.iter().any(|e| e.id == t.id) {
                        continue;
                    }
                    l.soundcloud.push(store::ScEntry {
                        id: t.id,
                        title: t.title.clone(),
                        artist: t.artist.clone(),
                        duration_ms: t.duration_ms,
                        permalink: t.permalink.clone(),
                        artwork: t.artwork.clone(),
                        file: None,
                    });
                }
            }
            persist_sc();

            let first = &picks[0];
            engine.play_stream(audio::StreamRequest {
                id: first.id,
                title: first.title.clone(),
                artist: first.artist.clone(),
                permalink: first.permalink.clone(),
                duration_hint: first.duration_ms as f32 / 1000.0,
            });
            w.set_sc_status(format!("Играю: {} — {}", first.artist, first.title).into());
            w.set_status(format!("{} — {}", first.artist, first.title).into());
            let _ = &refresh_sc;
        }
    });

    // ── Плеер ────────────────────────────────────────────────────────────────
    window.on_dashboard_play({
        let order = dashboard_order.clone();
        let lib = lib.clone();
        let engine = engine.clone();
        move |index| {
            let Ok(index) = usize::try_from(index) else { return };
            let Some(entry) = order.borrow().get(index).cloned() else { return };
            if let Some(command) = start_rows(&[entry], &lib.borrow(), 0) { engine.send(command); }
        }
    });
    window.on_preview_play({
        let engine = engine.clone();
        move |index| {
            if index >= 0 { engine.send(AudioCmd::PlayQueued(index as usize)); }
        }
    });
    window.on_preview_remove({
        let engine = engine.clone();
        move |index| {
            if index >= 0 { engine.send(AudioCmd::RemoveQueued(index as usize)); }
        }
    });
    let mini_visible = Rc::new(std::cell::Cell::new(false));
    window.on_open_mini({
        let main = window.as_weak();
        let mini = mini.as_weak();
        let visible = mini_visible.clone();
        move || {
            let (Some(main), Some(mini)) = (main.upgrade(), mini.upgrade()) else { return };
            mini.set_cover(main.get_now_playing_artwork());
            mini.set_has_cover(main.get_has_now_playing_artwork());
            mini.set_title_text(main.get_now_playing());
            mini.set_subtitle(main.get_status());
            mini.set_playing(main.get_playing());
            mini.set_progress(main.get_progress());
            mini.set_accent(main.get_accent());
            if mini.show().is_ok() {
                mini_shape::apply(mini.window());
                visible.set(true);
                let _ = main.hide();
            }
        }
    });
    mini.on_restore({
        let main = window.as_weak();
        let mini = mini.as_weak();
        let visible = mini_visible.clone();
        move || {
            if let Some(main) = main.upgrade() {
                if main.show().is_ok() {
                    visible.set(false);
                    if let Some(mini) = mini.upgrade() { let _ = mini.hide(); }
                }
            }
        }
    });
    mini.window().on_close_requested({
        let mini = mini.as_weak();
        move || {
            if let Some(mini) = mini.upgrade() { mini.invoke_restore(); }
            slint::CloseRequestResponse::KeepWindowShown
        }
    });
    mini.on_play_pause({
        let main = window.as_weak();
        move || { if let Some(main) = main.upgrade() { main.invoke_play_pause(); } }
    });
    mini.on_previous({
        let main = window.as_weak();
        move || { if let Some(main) = main.upgrade() { main.invoke_previous(); } }
    });
    mini.on_next({
        let main = window.as_weak();
        move || { if let Some(main) = main.upgrade() { main.invoke_next(); } }
    });
    mini.on_seek({
        let main = window.as_weak();
        move |value| { if let Some(main) = main.upgrade() { main.invoke_seek(value); } }
    });
    window.on_play_pause({
        let engine = engine.clone();
        move || engine.send(AudioCmd::TogglePause)
    });
    window.on_next({
        let engine = engine.clone();
        move || engine.send(AudioCmd::Next)
    });
    window.on_previous({
        let engine = engine.clone();
        move || engine.send(AudioCmd::Prev)
    });

    window.on_volume_changed({
        let engine = engine.clone();
        let lib = lib.clone();
        let persist = persist.clone();
        move |value| {
            let v = (value as f32).clamp(0.0, 1.0);
            engine.send(AudioCmd::SetVolume(v));
            lib.borrow_mut().volume = Some(v);
            persist();
        }
    });
    let seek_serial = Rc::new(std::cell::Cell::new(0u64));
    window.on_seek({
        let serial = seek_serial.clone();
        let window = window.as_weak();
        let engine = engine.clone();
        move |value| {
            let duration = engine.state.lock().map(|s| s.duration).unwrap_or(0.0);
            if duration > 0.0 {
                let target = value.clamp(0.0, 1.0);
                serial.set(serial.get() + 1);
                engine.send(AudioCmd::Seek(target * duration, serial.get()));
                if let Some(w) = window.upgrade() { w.set_progress(target); }
            }
        }
    });

    window.on_shuffle_toggled({
        let engine = engine.clone();
        let lib = lib.clone();
        let persist = persist.clone();
        move |enabled| {
            engine.send(AudioCmd::Shuffle(enabled));
            lib.borrow_mut().shuffle = Some(enabled);
            persist();
        }
    });

    window.on_eq_boost_toggled({
        let engine = engine.clone();
        move |on| engine.send(AudioCmd::Boost(on))
    });

    window.on_sc_add_to_playlist({
        let lib = lib.clone();
        let pending_add = pending_add.clone();
        let window = window.as_weak();
        let sc_results = sc_results.clone();
        move |index| {
            let i = index.max(0) as usize;
            let Some(t) = sc_results.borrow().get(i).cloned() else { return };
            if let Some(w) = window.upgrade() {
                if lib.borrow().playlists.is_empty() {
                    w.set_sc_status("Сначала создай плейлист в разделе «Плейлисты»".into());
                    return;
                }
                w.set_pick_title(format!("Добавить в плейлист: {}", t.title).into());
                *pending_add.borrow_mut() = Some(Pending::Search(store::ScEntry {
                    id: t.id, title: t.title, artist: t.artist, duration_ms: t.duration_ms,
                    permalink: t.permalink, artwork: t.artwork, file: None,
                }));
                w.set_pick_open(true);
            }
        }
    });
    window.on_eq_changed({
        let engine = engine.clone();
        let lib = lib.clone();
        let persist = persist.clone();
        move |bass, mid, treble| {
            let eq = [bass as f32, mid as f32, treble as f32];
            engine.send(AudioCmd::Eq(eq));
            lib.borrow_mut().eq = Some(eq);
            persist();
        }
    });

    window.on_apply_preset({
        let engine = engine.clone();
        let window = window.as_weak();
        let lib = lib.clone();
        let persist = persist.clone();
        move |name| {
            let (preset, bass, mid, treble) = match name.as_str() {
                "bass" => (1, 10.0, -2.0, 2.0),
                "vocal" => (2, -3.0, 5.0, 1.0),
                "rock" => (3, 5.0, -1.0, 6.0),
                _ => (0, 0.0, 0.0, 0.0),
            };
            if let Some(w) = window.upgrade() {
                w.set_eq_bass(bass);
                w.set_eq_mid(mid);
                w.set_eq_treble(treble);
                w.set_eq_preset(preset);
            }
            engine.send(AudioCmd::Eq([bass, mid, treble]));
            lib.borrow_mut().eq = Some([bass, mid, treble]);
            persist();
        }
    });

    window.on_reset_eq({
        let engine = engine.clone();
        let window = window.as_weak();
        let lib = lib.clone();
        let persist = persist.clone();
        move || {
            if let Some(w) = window.upgrade() {
                w.set_eq_bass(0.0);
                w.set_eq_mid(0.0);
                w.set_eq_treble(0.0);
                w.set_eq_preset(0);
                w.set_eq_boost_on(false);
                w.set_status("Эквалайзер сброшен".into());
            }
            engine.send(AudioCmd::Boost(false));
            engine.send(AudioCmd::Eq([0.0; 3]));
            lib.borrow_mut().eq = Some([0.0; 3]);
            persist();
        }
    });

    // ── Поиск по своей музыке ────────────────────────────────────────────────
    window.on_search({
        let selected = selected.clone();
        let refresh = refresh.clone();
        let window = window.as_weak();
        move |query| {
            let Some(w) = window.upgrade() else { return };
            w.set_query(query);
            w.set_menu_row(-1);
            selected.borrow_mut().clear();
            refresh();
        }
    });

    // ── Мост SoundCloud <-> UI ───────────────────────────────────────────────
    let (sc_tx, sc_rx) = channel::<ScEvent>();
    SC_CMD.with(|cell| {
        let (cmd_tx, cmd_rx) = channel::<ScCmd>();
        let tx = sc_tx.clone();
        std::thread::Builder::new()
            .name("echo-soundcloud".into())
            .spawn(move || {
                while let Ok(cmd) = cmd_rx.recv() {
                    match cmd {
                        ScCmd::Search(q) => match soundcloud::search(&q, 30) {
                            Ok(list) => {
                                let _ = tx.send(ScEvent::Results(q, list));
                            }
                            Err(e) => { let _ = tx.send(ScEvent::Error(e)); }
                        },
                        ScCmd::Wave(generation, query) => {
                            let result = soundcloud::search(&query, 30);
                            let _ = tx.send(ScEvent::Wave(generation, result));
                        }
                        ScCmd::Source(url) => {
                            let result = soundcloud::resolve_playlist(&url);
                            let _ = tx.send(ScEvent::Source(url, result));
                        }
                        ScCmd::ByLink(link) => match soundcloud::resolve_url(&link) {
                            Ok(track) => {
                                let _ = tx.send(ScEvent::Ready(vec![track]));
                            }
                            Err(_) => match soundcloud::resolve_playlist(&link) {
                                Ok(playlist) => { let _ = tx.send(ScEvent::Playlist(playlist)); }
                                Err(e) => { let _ = tx.send(ScEvent::Error(e)); }
                            }
                        }
                    }
                }
            })
            .ok();
        *cell.borrow_mut() = cmd_tx;
    });

    {
        let lib = lib.clone();
        let pending = source_pending.clone();
        let attempts = source_attempts.clone();
        let check_due = Rc::new(move || {
            let now = unix_now();
            let due: Vec<_> = lib.borrow().wave_sources.iter().filter(|s| {
                s.enabled && now.saturating_sub(s.checked_at) >= 86_400 &&
                attempts.borrow().get(&s.url).is_none_or(|at| now.saturating_sub(*at) >= 3600)
            }).map(|s| s.url.clone()).collect();
            for url in due { schedule_source(&url, &pending, &attempts); }
        });
        check_due();
        let timer = Timer::default();
        timer.start(TimerMode::Repeated, std::time::Duration::from_secs(60), move || check_due());
        std::mem::forget(timer);
    }

    {
        let window = window.as_weak();
        let lib = lib.clone();
        let persist = persist.clone();
        let sc_results = sc_results.clone();
        let sc_chosen = sc_chosen.clone();
        let sc_model = sc_model.clone();
        let refresh_events = refresh.clone();
        let wave = wave.clone();
        let engine = engine.clone();
        let pending_sources = source_pending.clone();
        let pending_link_history = pending_link_history.clone();
        let source_rows = wave_sources.clone();
        let timer = Timer::default();
        timer.start(TimerMode::Repeated, std::time::Duration::from_millis(120), move || {
            while let Ok(ev) = sc_rx.try_recv() {
                let Some(w) = window.upgrade() else { return };
                match ev {
                    ScEvent::Source(url, result) => {
                        if !pending_sources.borrow_mut().remove(&url) { continue; }
                        match result {
                            Ok(playlist) => {
                                let tracks = playlist.tracks.into_iter().map(|t| store::ScEntry {
                                    id: t.id, title: t.title, artist: t.artist, duration_ms: t.duration_ms,
                                    permalink: t.permalink, artwork: t.artwork, file: None,
                                }).collect::<Vec<_>>();
                                let mut l = lib.borrow_mut();
                                if let Some(source) = l.wave_sources.iter_mut().find(|s| s.url == url) {
                                    source.title = playlist.title;
                                    source.tracks = tracks;
                                    source.checked_at = unix_now();
                                } else {
                                    l.wave_sources.push(store::WaveSource { url, title: playlist.title,
                                        tracks, enabled: true, checked_at: unix_now() });
                                }
                                source_rows.set_vec(wave_source_rows(&l));
                                drop(l);
                                persist();
                                w.set_wave_link("".into());
                                w.set_wave_source_status("Плейлист обновлён".into());
                            }
                            Err(e) => { w.set_wave_source_status(format!("Не удалось обновить: {e}").into()); }
                        }
                    }
                    ScEvent::Wave(generation, result) => {
                        let mut wave = wave.borrow_mut();
                        if !wave.active || wave.generation != generation { continue; }
                        wave.pending = false;
                        let mut tracks = match result {
                            Ok(tracks) => tracks,
                            Err(e) => {
                                wave.stop();
                                engine.send(AudioCmd::ClearWave);
                                w.set_wave_active(false);
                                w.set_wave_status(format!("SoundCloud недоступен: {e}").into());
                                continue;
                            }
                        };
                        fastrand::shuffle(&mut tracks);
                        let mut artists = std::collections::HashMap::<String, usize>::new();
                        let mut selected = Vec::new();
                        for track in tracks {
                            if wave.seen.contains(&track.id) || track.permalink.is_empty() { continue; }
                            let artist = track.artist.to_lowercase();
                            let count = artists.entry(artist).or_default();
                            if *count >= 2 { continue; }
                            *count += 1;
                            wave.seen.insert(track.id);
                            wave.owned.insert(track.id);
                            if let Some(url) = &track.artwork { let _ = covers.send((track.id, url.clone())); }
                            selected.push(track);
                            if selected.len() >= 6 { break; }
                        }
                        if selected.is_empty() {
                            wave.misses += 1;
                            if wave.misses >= wave.seeds.len() {
                                wave.seeds.clear();
                                if wave.owned.is_empty() {
                                    wave.stop();
                                    w.set_wave_active(false);
                                    w.set_wave_status("Новых треков нет. Сбрось историю или добавь источники".into());
                                }
                            } else {
                                request_wave(&mut wave);
                            }
                            continue;
                        }
                        wave.misses = 0;
                        for track in selected {
                            let req = audio::StreamRequest::from_track(&track);
                            wave.tracks.insert(track.id, track);
                            if wave.first.is_none() {
                                wave.first = Some(req.id);
                                wave.requested_at = Some(std::time::Instant::now());
                                engine.send(AudioCmd::PlayStream(req));
                            } else {
                                engine.send(AudioCmd::EnqueueWave(audio::Item::Cloud(req)));
                            }
                        }
                        w.set_wave_status("Подбор по избранному и истории · играет".into());
                    }
                    ScEvent::Results(query, list) => {
                        let saved_ids = lib.borrow().sc_favorite_ids();
                        for t in &list {
                            if let Some(url) = &t.artwork { let _ = covers.send((t.id, url.clone())); }
                        }
                        hls::prepare(list.iter().take(3).map(|t| t.id).collect());
                        let items = sc_items(&list, &BTreeSet::new(), &saved_ids);
                        let n = items.len();
                        *sc_results.borrow_mut() = list;
                        sc_chosen.borrow_mut().clear();
                        sc_model.set_vec(items);
                        w.set_sc_busy(false);
                        w.set_sc_status(format!("«{query}» — найдено {n}").into());
                    }
                    ScEvent::Ready(tracks) => {
                        let linked_url = pending_link_history.borrow_mut().take();
                        if tracks.is_empty() {
                            w.set_sc_busy(false);
                            w.set_sc_status("Нечего играть".into());
                            continue;
                        }
                        // SoundCloud отдаёт только HLS: файла на диске нет,
                        // поэтому трек запоминается ссылкой с метаданными и
                        // сразу играет потоком.
                        let mut first: Option<store::ScEntry> = None;
                        {
                            let mut l = lib.borrow_mut();
                            // Старый формат: фиксируем текущий список избранного
                            // до добавления новых записей.
                            if l.sc_favorites.is_none() {
                                l.sc_favorites = Some(l.sc_favorite_ids());
                            }
                            for t in &tracks {
                                let entry = store::ScEntry {
                                    id: t.id,
                                    title: t.title.clone(),
                                    artist: t.artist.clone(),
                                    duration_ms: t.duration_ms,
                                    permalink: t.permalink.clone(),
                                    artwork: t.artwork.clone(),
                                    file: None,
                                };
                                if first.is_none() {
                                    first = Some(entry.clone());
                                }
                                l.remember_sc(entry);
                            }
                            if let (Some(url), Some(track)) = (linked_url.as_deref(), tracks.first()) {
                                l.remember_link(url, &track.title, &track.artist);
                            }
                        }
                        persist();
                        refresh_sc_history(&w, &lib.borrow());

                        if let Some(e) = first {
                            let label = format!("{} — {}", e.artist, e.title);
                            if let Some(url) = e.artwork { let _ = covers.send((e.id, url)); }
                            sc_chosen.borrow_mut().clear();
                            let items = sc_items(&tracks, &BTreeSet::new(), &lib.borrow().sc_favorite_ids());
                            *sc_results.borrow_mut() = tracks;
                            sc_model.set_vec(items);
                            w.set_sc_status(label.into());
                            w.invoke_sc_play(0);
                        }
                        w.set_sc_busy(false);
                    }
                    ScEvent::Playlist(playlist) => {
                        {
                            let mut l = lib.borrow_mut();
                            for t in &playlist.tracks {
                                l.remember_sc(store::ScEntry { id: t.id, title: t.title.clone(), artist: t.artist.clone(), duration_ms: t.duration_ms, permalink: t.permalink.clone(), artwork: t.artwork.clone(), file: None });
                            }
                        }
                        persist();
                        refresh_events();
                        w.set_sc_busy(false);
                        w.set_sc_status(format!("Плейлист «{}»: {} треков — выбери, куда добавить", playlist.title, playlist.tracks.len()).into());
                        *pending_add.borrow_mut() = Some(Pending::Playlist(playlist.clone()));
                        w.set_pick_title(format!("Плейлист «{}» — добавить в:", playlist.title).into());
                        w.set_pick_open(true);
                    }
                    ScEvent::Error(e) => {
                        pending_link_history.borrow_mut().take();
                        w.set_sc_busy(false);
                        w.set_sc_status(e.clone().into());
                        w.set_status(e.into());
                    }
                }
            }
        });
        std::mem::forget(timer);
    }

    window.set_output_devices(output_labels());
    window.on_output_refresh({
        let weak = window.as_weak();
        move || { if let Some(w) = weak.upgrade() { w.set_output_devices(output_labels()); } }
    });
    window.on_output_selected({
        let engine = engine.clone();
        let weak = window.as_weak();
        move |label| {
            let name = if label.as_str() == DEFAULT_OUTPUT_LABEL { None } else { Some(label.to_string()) };
            if let Some(w) = weak.upgrade() { w.set_output_status("Переключаю устройство…".into()); }
            engine.send(AudioCmd::OutputDevice(name));
        }
    });

    // ── Таймер состояния ─────────────────────────────────────────────────────
    let update_window = window.as_weak();
    let last_cover = std::cell::Cell::new(None);
    let last_local_cover = RefCell::new(None::<PathBuf>);
    let last_details = RefCell::new(None::<PathBuf>);
    let cover_results = sc_results.clone();
    let cover_model = sc_model.clone();
    let cover_rows = model.clone();
    let update_engine = engine.clone();
    let update_wave = wave.clone();
    let update_lib = lib.clone();
    let update_order = row_order.clone();
    let update_view = view.clone();
    let update_rows = model.clone();
    let update_dashboard = dashboard_model.clone();
    let update_dashboard_order = dashboard_order.clone();
    let update_queue = queue_model.clone();
    let last_queue = RefCell::new(Vec::<audio::Item>::new());
    let update_mini = mini.as_weak();
    let update_mini_visible = mini_visible.clone();
    let mini_shape_size = std::cell::Cell::new(None::<(u32, u32, u32)>);
    let history_last = RefCell::new(None::<store::FavoriteRef>);
    let history_persist = persist.clone();
    let output_revision = std::cell::Cell::new(0u64);
    let history_refresh = refresh.clone();
    let (detail_request, detail_jobs) = std::sync::mpsc::channel::<PathBuf>();
    let (detail_result, detail_results) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        while let Ok(mut path) = detail_jobs.recv() {
            while let Ok(newer) = detail_jobs.try_recv() { path = newer; }
            let lyrics = track_details::lyrics(&path);
            let peaks = track_details::waveform(&path);
            let _ = detail_result.send((path, peaks, lyrics));
        }
    });
    let lyrics_cache = RefCell::new(Vec::<(f32, String)>::new());
    let timer = Rc::new(Timer::default());
    let timer_weak = Rc::downgrade(&timer);
    let last_highlight = RefCell::new(None::<(Option<PathBuf>, Option<u64>, u64)>);
    timer.start(TimerMode::Repeated, std::time::Duration::from_millis(100), move || {
        let Some(w) = update_window.upgrade() else { return };
        use slint::Model;
        let Ok(current) = update_engine.state.lock().map(|s| s.stream_id) else { return };
        let mut change = last_cover.replace(current) != current;
        for id in images.try_iter().take(6) {
            if let Some(dir) = store::hls_dir() {
                media_cache::invalidate(&dir.join(format!("cover-{id}.jpg")));
            }
            change |= current == Some(id);
            let Some(image) = cached_cover(id) else { continue };
            if let Some(i) = update_order.borrow().iter().position(|r| matches!(r, store::FavoriteRef::SoundCloud(k) if *k == id)) {
                if let Some(mut item) = cover_rows.row_data(i) {
                    item.artwork = image.clone();
                    item.has_artwork = true;
                    cover_rows.set_row_data(i, item);
                }
            }
            if let Some(i) = cover_results.borrow().iter().position(|t| t.id == id) {
                if let Some(mut item) = cover_model.row_data(i) {
                    item.artwork = image;
                    item.has_artwork = true;
                    cover_model.set_row_data(i, item);
                }
            }
        }
        if change {
            let image = current.and_then(cached_cover);
            update_cover_colors(&w, image.as_ref());
            w.set_has_now_playing_artwork(image.is_some());
            w.set_now_playing_artwork(image.unwrap_or_default());
        }
        let changed: std::collections::HashSet<_> = media_cache::poll().into_iter().collect();
        if !changed.is_empty() {
            let media_for = |entry: &store::FavoriteRef| -> Option<media_cache::Media> {
                match entry {
                    store::FavoriteRef::Local(path) if changed.contains(path) => Some(media_cache::get(path)),
                    store::FavoriteRef::SoundCloud(id) => {
                        let path = store::hls_dir()?.join(format!("cover-{id}.jpg"));
                        changed.contains(&path).then(|| media_cache::get(&path))
                    }
                    _ => None,
                }
            };
            if !update_order.borrow().is_empty() {
                for (i, entry) in update_order.borrow().iter().enumerate() {
                    if let Some(media) = media_for(entry) { update_track_media(&update_rows, i, media); }
                }
            } else {
                for (i, path) in update_view.borrow().iter().enumerate() {
                    if changed.contains(path) { update_track_media(&update_rows, i, media_cache::get(path)); }
                }
            }
            for (i, entry) in update_dashboard_order.borrow().iter().enumerate() {
                if let Some(media) = media_for(entry) { update_track_media(&update_dashboard, i, media); }
            }
            for (i, item) in last_queue.borrow().iter().enumerate() {
                match item {
                    audio::Item::Local(path) if changed.contains(path) => update_track_media(&update_queue, i, media_cache::get(path)),
                    audio::Item::Cloud(req) => {
                        if let Some(media) = media_for(&store::FavoriteRef::SoundCloud(req.id)) { update_track_media(&update_queue, i, media); }
                    }
                    _ => {}
                }
            }
            for (i, entry) in cover_results.borrow().iter().enumerate() {
                if let Some(media) = media_for(&store::FavoriteRef::SoundCloud(entry.id)) {
                    if let Some(cover) = media.cover {
                        if let Some(mut item) = cover_model.row_data(i) {
                            item.artwork = cover; item.has_artwork = true;
                            cover_model.set_row_data(i, item);
                        }
                    }
                }
            }
            if w.get_page() == "playlists" { history_refresh(); }
        }
        let Ok(state) = update_engine.state.lock().map(|state| state.clone()) else { return };
        if output_revision.replace(state.output_revision) != state.output_revision {
            w.set_output_name(state.output_device.as_deref().unwrap_or(DEFAULT_OUTPUT_LABEL).into());
            if let Some(error) = &state.output_error {
                w.set_output_status(format!("Не удалось переключить устройство: {error}").into());
            } else {
                w.set_output_status("Устройство вывода выбрано".into());
                update_lib.borrow_mut().output_device = state.output_device.clone();
                history_persist();
            }
        }
        let heard_id = {
            let mut wave = update_wave.borrow_mut();
            if wave.active {
                if state.stream_id.is_some_and(|id| wave.owned.contains(&id)) {
                    wave.started = true;
                }
                let switched = wave.started && !state.stream_id.is_some_and(|id| wave.owned.contains(&id));
                let failed = !wave.started && wave.requested_at.is_some_and(|at| at.elapsed() > std::time::Duration::from_secs(60));
                if switched || failed {
                    wave.stop();
                    update_engine.send(AudioCmd::ClearWave);
                    w.set_wave_active(false);
                    w.set_wave_status(if failed { "Не удалось запустить трек" } else { "Волна остановлена" }.into());
                } else if wave.started {
                    let upcoming = state.queued.iter().filter(|item| matches!(item,
                        audio::Item::Cloud(req) if wave.owned.contains(&req.id))).count();
                    if upcoming <= 2 {
                        feed_source_wave(&mut wave, &update_engine);
                        request_wave(&mut wave);
                        if upcoming == 0 && wave.source_pool.is_empty() && wave.seeds.is_empty()
                            && !state.playing && !state.paused {
                            wave.stop();
                            w.set_wave_active(false);
                            w.set_wave_status("Треки источников закончились".into());
                        }
                    }
                }
            }
            let id = state.stream_id.filter(|id| wave.active && wave.owned.contains(id));
            wave.heard.observe(id, state.playing && !state.paused, state.duration, std::time::Instant::now())
        };
        if let Some(id) = heard_id {
            let mut library = update_lib.borrow_mut();
            if !library.wave_heard.contains(&id) {
                library.wave_heard.push(id);
                drop(library);
                history_persist();
            }
        }
        if let Some(timer) = timer_weak.upgrade() {
            let interval = std::time::Duration::from_millis(if state.playing && !state.paused { 100 } else { 500 });
            if timer.interval() != interval { timer.set_interval(interval); }
        }
        if *last_queue.borrow() != state.queued {
            let items = state.queued.iter().enumerate().map(|(i, item)| {
                let (title, duration, artwork, is_stream) = match item {
                    audio::Item::Local(path) => (track_title(path), probe_duration(path).map(format_time).unwrap_or_default(), local_cover(path), false),
                    audio::Item::Cloud(req) => (format!("{} — {}", req.artist, req.title), format_time(req.duration_hint), cached_cover(req.id), true),
                };
                TrackItem { index: i as i32, title: title.into(), duration: duration.into(), has_artwork: artwork.is_some(), artwork: artwork.unwrap_or_default(), is_stream, ..Default::default() }
            }).collect::<Vec<_>>();
            update_queue.set_vec(items);
            *last_queue.borrow_mut() = state.queued.clone();
        }
        if let Some(path) = state.track.as_ref().filter(|path| changed.contains(*path)) {
            let cover = local_cover(path);
            update_cover_colors(&w, cover.as_ref());
            w.set_has_now_playing_artwork(cover.is_some());
            w.set_now_playing_artwork(cover.unwrap_or_default());
        }
        if let Some(id) = state.stream_id {
            if let Some(path) = store::hls_dir().map(|d| d.join(format!("cover-{id}.jpg"))) {
                if changed.contains(&path) {
                    let cover = media_cache::picture(&path);
                    update_cover_colors(&w, cover.as_ref());
                    w.set_has_now_playing_artwork(cover.is_some());
                    w.set_now_playing_artwork(cover.unwrap_or_default());
                }
            }
        }
        let playing_entry = if state.playing && !state.paused {
            state.stream_id.map(store::FavoriteRef::SoundCloud)
                .or_else(|| state.track.clone().map(store::FavoriteRef::Local))
        } else { None };
        let history_changed = playing_entry.is_some() && *history_last.borrow() != playing_entry;
        if history_changed {
            *history_last.borrow_mut() = playing_entry.clone();
            if let Some(entry) = playing_entry {
                let mut l = update_lib.borrow_mut();
                if let store::FavoriteRef::SoundCloud(id) = &entry {
                    if let Some(track) = update_wave.borrow_mut().tracks.remove(id) {
                        if l.sc_favorites.is_none() { l.sc_favorites = Some(l.sc_favorite_ids()); }
                        if !l.soundcloud.iter().any(|e| e.id == *id) {
                            l.wave_discovered.push(*id);
                        }
                        l.remember_sc(store::ScEntry {
                            id: track.id, title: track.title, artist: track.artist,
                            duration_ms: track.duration_ms, permalink: track.permalink,
                            artwork: track.artwork, file: None,
                        });
                    }
                }
                l.listening_history.retain(|e| e != &entry);
                l.listening_history.insert(0, entry);
                l.listening_history.truncate(100);
                l.prune_wave_metadata();
            }
            history_persist();
        }
        if state.stream_id.is_some() {
            if last_local_cover.borrow().is_some() {
                lyrics_cache.borrow_mut().clear();
                w.set_lyric_lines(ModelRc::default());
                w.set_waveform(ModelRc::default());
                w.set_active_lyric(-1);
            }
            *last_local_cover.borrow_mut() = None;
        } else if *last_local_cover.borrow() != state.track {
            *last_local_cover.borrow_mut() = state.track.clone();
            *last_details.borrow_mut() = None;
            if let Some(path) = &state.track { media_cache::prioritize(path); }
            lyrics_cache.borrow_mut().clear();
            w.set_lyric_lines(ModelRc::default());
            w.set_waveform(ModelRc::default());
            w.set_active_lyric(-1);
            let artwork = state.track.as_deref().and_then(local_cover);
            update_cover_colors(&w, artwork.as_ref());
            w.set_has_now_playing_artwork(artwork.is_some());
            w.set_now_playing_artwork(artwork.unwrap_or_default());
        }
        if w.get_now_view_open() && state.stream_id.is_none() && *last_details.borrow() != state.track {
            if let Some(path) = &state.track {
                let _ = detail_request.send(path.clone());
                *last_details.borrow_mut() = Some(path.clone());
            }
        }
        if state.stream_id.is_some() || state.track.is_none() {
            if !lyrics_cache.borrow().is_empty() {
                lyrics_cache.borrow_mut().clear();
                w.set_lyric_lines(ModelRc::default());
                w.set_waveform(ModelRc::default());
                w.set_active_lyric(-1);
            }
        }
        for (path, peaks, lyrics) in detail_results.try_iter() {
            if state.stream_id.is_some() || state.track.as_ref() != Some(&path) { continue; }
            w.set_waveform(ModelRc::new(VecModel::from(peaks)));
            w.set_lyric_lines(ModelRc::new(VecModel::from(lyrics.iter().map(|(time, text)| LyricLine {
                time: *time, text: text.as_str().into(),
            }).collect::<Vec<_>>())));
            *lyrics_cache.borrow_mut() = lyrics;
        }
        let active = lyrics_cache.borrow().iter().rposition(|(time, _)| *time >= 0.0 && *time <= state.position);
        if w.get_active_lyric() != active.map_or(-1, |i| i as i32) {
            w.set_active_lyric(active.map_or(-1, |i| i as i32));
        }

        if w.get_seek_preview() < 0.0 && state.seek_done == seek_serial.get() {
            let fraction = if state.duration > 0.0 {
                (state.position / state.duration).clamp(0.0, 1.0)
            } else {
                0.0
            };
            w.set_progress(fraction);
        }
        w.set_time_label(format!("{} / {}", format_time(state.position), format_time(state.duration)).into());
        w.set_playing(state.playing && !state.paused);
        if update_mini_visible.get() {
            if let Some(mini) = update_mini.upgrade() {
                let size = mini.window().size();
                let shape = (size.width, size.height, mini.window().scale_factor().to_bits());
                if mini_shape_size.get() != Some(shape) && mini_shape::apply(mini.window()) {
                    mini_shape_size.set(Some(shape));
                }
                mini.set_cover(w.get_now_playing_artwork());
                mini.set_has_cover(w.get_has_now_playing_artwork());
                mini.set_title_text(w.get_now_playing());
                mini.set_subtitle(w.get_status());
                mini.set_playing(w.get_playing());
                mini.set_progress(w.get_progress());
            }
        } else {
            mini_shape_size.set(None);
        }
        // Сердечко в нижнем плеере повторяет состояние избранного для текущего трека.
        let lib_ref = update_lib.borrow();
        let fav = match (state.track.as_ref(), state.stream_id) {
            (Some(t), _) => lib_ref.favorites.contains(t),
            (None, Some(id)) => lib_ref.sc_favorite_ids().contains(&id),
            (None, None) => false,
        };
        drop(lib_ref);
        if w.get_current_favorite() != fav {
            w.set_current_favorite(fav);
        }

        let highlight_key = (state.track.clone(), state.stream_id, view_revision.get());
        let update_highlight = last_highlight.borrow().as_ref() != Some(&highlight_key);
        if update_highlight { *last_highlight.borrow_mut() = Some(highlight_key); }
        if let Some(label) = &state.stream_label {
            if w.get_now_playing() != label.as_str() {
                w.set_now_playing(label.as_str().into());
            }
            // Сетевой трек подсвечиваем по строке избранного, а не по очереди.
            if update_highlight {
            let highlighted = if !update_order.borrow().is_empty() {
                update_order
                    .borrow()
                    .iter()
                    .position(|e| matches!(e, store::FavoriteRef::SoundCloud(id) if Some(*id) == state.stream_id))
                    .map(|i| i as i32)
                    .unwrap_or(-1)
            } else {
                -1
            };
            if w.get_current_index() != highlighted {
                w.set_current_index(highlighted);
            }
            }
        } else if let Some(track) = &state.track {
            let title = track_title(track);
            if w.get_now_playing() != title.as_str() {
                w.set_now_playing(title.into());
            }
            if update_highlight {
            let visible = if !update_order.borrow().is_empty() {
                update_order.borrow().iter().position(|e| matches!(e, store::FavoriteRef::Local(p) if p == track))
            } else {
                update_view.borrow().iter().position(|p| p == track)
            };
            let index = visible.map_or(-1, |i| i as i32);
            if w.get_current_index() != index { w.set_current_index(index); }
            }
        }

        let status = match &state.error {
            Some(error) => error.clone(),
            None if state.playing && !state.paused => "Играет".to_string(),
            None if state.paused => "Пауза".to_string(),
            None if state.track.is_some() => "Остановлено".to_string(),
            None => "Готов к воспроизведению".to_string(),
        };
        if w.get_status() != status.as_str() && !w.get_sc_busy() {
            w.set_status(status.into());
        }
        drop(state);
        if history_changed && w.get_page() == "dashboard" { history_refresh(); }
    });

    // Sample the audio envelope only while the dashboard is visible.
    let beat_timer = Rc::new(Timer::default());
    let beat_timer_weak = Rc::downgrade(&beat_timer);
    let beat_window = window.as_weak();
    beat_timer.start(TimerMode::Repeated, std::time::Duration::from_millis(250), move || {
        let Some(w) = beat_window.upgrade() else { return };
        let visible = w.window().is_visible() && w.get_page() == "dashboard" && w.get_playing();
        if let Some(timer) = beat_timer_weak.upgrade() {
            let interval = std::time::Duration::from_millis(if visible { 33 } else { 250 });
            if timer.interval() != interval { timer.set_interval(interval); }
        }
        let level = if visible { audio::beat_level().clamp(0.0, 1.0) } else { 0.0 };
        if (w.get_wave_beat() - level).abs() > 0.015 || level == 0.0 {
            w.set_wave_beat(level);
        }
    });

    // ── Акцент интерфейса ────────────────────────────────────────────────────
    {
        // Списки пресетов заполняются один раз и живут в UI-глобалах.
        let preset = AccentPresets::get(&window);
        preset.set_ids(ModelRc::new(VecModel::from(
            ACCENTS.iter().map(|a| slint::SharedString::from(a.0)).collect::<Vec<_>>(),
        )));
        preset.set_names(ModelRc::new(VecModel::from(
            ACCENTS.iter().map(|a| slint::SharedString::from(a.1)).collect::<Vec<_>>(),
        )));
        preset.set_colors(ModelRc::new(VecModel::from(
            ACCENTS.iter().map(|a| accent_rgb(a.2)).collect::<Vec<_>>(),
        )));
        preset.set_colors_2(ModelRc::new(VecModel::from(
            ACCENTS.iter().map(|a| accent_rgb(a.3)).collect::<Vec<_>>(),
        )));

        let weak = window.as_weak();
        let lib_rc = lib.clone();
        let persist_rc = persist.clone();
        window.on_valid_hex(|s| hex_color(&s).is_some());
        window.on_format_hex(|c| format!("#{:02X}{:02X}{:02X}", c.red(), c.green(), c.blue()).into());
        window.on_parse_hex(|s| accent_rgb(hex_color(&s).unwrap_or_default()));
        window.on_player_panel_changed({
            let lib = lib.clone();
            let persist = persist.clone();
            move |visible| {
                lib.borrow_mut().player_panel_visible = Some(visible);
                persist();
            }
        });
        window.on_save_accent({
            let lib = lib.clone();
            let persist = persist.clone();
            let weak = window.as_weak();
            move |first, second| {
                let (Some(a), Some(b)) = (hex_color(&first), hex_color(&second)) else { return };
                lib.borrow_mut().accent_gradient = Some([a, b]);
                if let Some(w) = weak.upgrade() {
                    let palette = Palette::get(&w);
                    palette.set_accent(accent_rgb(a));
                    palette.set_accent_2(accent_rgb(b));
                    w.set_accent(accent_rgb(a));
                    w.set_accent_2(accent_rgb(b));
                    w.set_custom_accent(true);
                }
                persist();
            }
        });
        window.on_preview_accent({
            let weak = window.as_weak();
            move |first, second| {
                let (Some(a), Some(b)) = (hex_color(&first), hex_color(&second)) else { return };
                if let Some(w) = weak.upgrade() {
                    let a = accent_rgb(a);
                    let b = accent_rgb(b);
                    let palette = Palette::get(&w);
                    palette.set_accent(a);
                    palette.set_accent_2(b);
                    w.set_accent(a);
                    w.set_accent_2(b);
                }
            }
        });
        window.on_save_gradient({
            let lib = lib.clone();
            let persist = persist.clone();
            let weak = window.as_weak();
            move |top, bottom| {
                let (Some(a), Some(b)) = (hex_color(&top), hex_color(&bottom)) else { return };
                lib.borrow_mut().gradient = Some([a,b]);
                if let Some(w) = weak.upgrade() {
                    w.set_sky(accent_rgb(a));
                    w.set_floor_color(accent_rgb(b));
                    w.set_gradient_enabled(true);
                }
                persist();
            }
        });
        window.on_accent_chosen(move |id| {
            let pick = accent_index(id.as_str());
            let (accent, accent_2) = (accent_rgb(ACCENTS[pick].2), accent_rgb(ACCENTS[pick].3));
            if let Some(w) = weak.upgrade() {
                let palette = Palette::get(&w);
                palette.set_accent(accent);
                palette.set_accent_2(accent_2);
                w.set_accent(accent);
                w.set_accent_2(accent_2);
                w.set_accent_pick(pick as i32);
                w.set_accent_name(ACCENTS[pick].1.into());
                w.set_custom_accent(false);
            }
            lib_rc.borrow_mut().accent_gradient = None;
            lib_rc.borrow_mut().accent = Some(ACCENTS[pick].0.to_string());
            persist_rc();
        });
    }

    // ── Восстановление состояния ─────────────────────────────────────────────
    {
        let l = lib.borrow();
        let volume = l.volume.unwrap_or(0.8);
        window.set_volume(volume);
        if let Some(eq) = l.eq {
            window.set_eq_bass(eq[0]);
            window.set_eq_mid(eq[1]);
            window.set_eq_treble(eq[2]);
            engine.send(AudioCmd::Eq(eq));
        }
        window.set_shuffle(l.shuffle.unwrap_or(false));
        engine.send(AudioCmd::Shuffle(l.shuffle.unwrap_or(false)));
        engine.send(AudioCmd::SetVolume(volume));
        if let Some(name) = l.output_device.clone() {
            engine.send(AudioCmd::OutputDevice(Some(name)));
        }
        engine.send(AudioCmd::Queue(l.queue.clone()));

        // Акцент: цвет выставляется в глобал до первого кадра, чтобы не было
        // вспышки фиолетового при старте.
        let pick = accent_index(l.accent.as_deref().unwrap_or("violet"));
        let (accent, accent_2) = (accent_rgb(ACCENTS[pick].2), accent_rgb(ACCENTS[pick].3));
        let palette = Palette::get(&window);
        palette.set_accent(accent);
        palette.set_accent_2(accent_2);
        window.set_accent(accent);
        window.set_accent_2(accent_2);
        window.set_accent_pick(pick as i32);
        window.set_accent_name(ACCENTS[pick].1.into());
        if let Some([a, b]) = l.accent_gradient {
            palette.set_accent(accent_rgb(a));
            palette.set_accent_2(accent_rgb(b));
            window.set_accent(accent_rgb(a));
            window.set_accent_2(accent_rgb(b));
            window.set_custom_accent(true);
        }
        window.set_player_panel_visible(l.player_panel_visible.unwrap_or(true));
        if let Some([a,b]) = l.gradient {
            window.set_sky(accent_rgb(a));
            window.set_floor_color(accent_rgb(b));
            window.set_gradient_enabled(true);
        }
        window.set_profile_name(l.profile_name().into());
        if let Some(background) = l.background_image.as_deref().and_then(load_background) {
            window.set_background_image(background);
            window.set_has_background_image(true);
        }
        window.set_background_opacity(l.background_opacity.unwrap_or(0.65).clamp(0.1, 1.0));
        if let Some(avatar) = l.profile_avatar.as_deref().and_then(load_cover) {
            window.set_profile_avatar(avatar);
            window.set_profile_has_avatar(true);
        }
        let play = l.hotkeys.get("play").cloned().unwrap_or_default();
        let next = l.hotkeys.get("next").cloned().unwrap_or_default();
        let prev = l.hotkeys.get("prev").cloned().unwrap_or_default();
        window.set_hotkey_play(play.clone().into());
        window.set_hotkey_next(next.clone().into());
        window.set_hotkey_prev(prev.clone().into());
        #[cfg(windows)]
        global_play.set(global_key::parse(&play));
        global_next.set(global_key::parse(&next));
        global_prev.set(global_key::parse(&prev));
    }
    refresh();

    // ── Настройки: ник, аватар, закрытие ─────────────────────────────────────
    window.on_background_pick({
        let lib = lib.clone();
        let persist = persist.clone();
        let weak = window.as_weak();
        move || {
            let Some(path) = FileDialog::new()
                .add_filter("Фотографии", &["png", "jpg", "jpeg", "webp", "bmp"])
                .pick_file() else { return };
            let Some(image) = load_background(&path) else { return };
            let Some(copied) = store::import_cover(&path) else { return };
            lib.borrow_mut().background_image = Some(copied);
            persist();
            if let Some(w) = weak.upgrade() {
                w.set_background_image(image);
                w.set_has_background_image(true);
            }
        }
    });
    window.on_background_clear({
        let lib = lib.clone();
        let persist = persist.clone();
        let weak = window.as_weak();
        move || {
            lib.borrow_mut().background_image = None;
            persist();
            if let Some(w) = weak.upgrade() {
                w.set_has_background_image(false);
                w.set_background_image(Image::default());
            }
        }
    });
    window.on_background_opacity_changed({
        let lib = lib.clone();
        let persist = persist.clone();
        move |value| {
            lib.borrow_mut().background_opacity = Some(value.clamp(0.1, 1.0));
            persist();
        }
    });
    {
        let lib_rc = lib.clone();
        let persist_rc = persist.clone();
        let weak = window.as_weak();
        window.on_settings_name_changed(move |name| {
            let trimmed = name.trim().to_string();
            if trimmed.is_empty() {
                return;
            }
            lib_rc.borrow_mut().profile_name = Some(trimmed.clone());
            persist_rc();
            if let Some(w) = weak.upgrade() {
                w.set_profile_name(trimmed.into());
            }
        });
    }
    {
        let lib_rc = lib.clone();
        let persist_rc = persist.clone();
        let weak = window.as_weak();
        window.on_settings_avatar_pick(move || {
            let Some(path) = FileDialog::new()
                .add_filter("Картинка", &["png", "jpg", "jpeg", "webp", "bmp"])
                .pick_file()
            else {
                return;
            };
            let Some(copied) = store::import_cover(&path) else { return };
            lib_rc.borrow_mut().profile_avatar = Some(copied.clone());
            persist_rc();
            if let Some(w) = weak.upgrade() {
                if let Some(img) = load_cover(&copied) {
                    w.set_profile_avatar(img);
                    w.set_profile_has_avatar(true);
                }
            }
        });
    }
    {
        let weak = window.as_weak();
        window.on_settings_close(move || {
            if let Some(w) = weak.upgrade() {
                w.set_settings_open(false);
            }
        });
    }
    window.on_open_info_link(open_project_github);

    // ── Горячие клавиши ─────────────────────────────────────────────────────
    {
        let weak = window.as_weak();
        window.on_hotkey_begin_record(move |action| {
            if let Some(w) = weak.upgrade() {
                w.set_hotkey_recording(true);
                w.set_hotkey_recording_action(action);
            }
        });
    }
    {
        window.on_format_key(move |raw| key_display_name(raw.as_str()).into());
    }
    {
        let lib_rc = lib.clone();
        let persist_rc = persist.clone();
        let weak = window.as_weak();
        #[cfg(windows)]
        let global_play = global_play.clone();
        #[cfg(windows)]
        let global_next = global_next.clone();
        #[cfg(windows)]
        let global_prev = global_prev.clone();
        window.on_hotkey_recorded(move |action, key| {
            let key = key.to_string();
            let action = action.to_string();
            if key.is_empty() {
                return;
            }
            {
                let mut l = lib_rc.borrow_mut();
                // Один клавишей может владеть только одно действие — снимаем дубликаты.
                l.hotkeys.retain(|_, v| *v != key);
                l.hotkeys.insert(action.clone(), key.clone());
            }
            persist_rc();
            if let Some(w) = weak.upgrade() {
                w.set_hotkey_recording(false);
                w.set_hotkey_recording_action("".into());
                match action.as_str() {
                    "play" => w.set_hotkey_play(key.clone().into()),
                    "next" => w.set_hotkey_next(key.clone().into()),
                    "prev" => w.set_hotkey_prev(key.clone().into()),
                    _ => {}
                }
            }
            #[cfg(windows)]
            if action == "play" {
                global_play.set(global_key::parse(&key));
            }
            #[cfg(windows)]
            if action == "next" { global_next.set(global_key::parse(&key)); }
            #[cfg(windows)]
            if action == "prev" { global_prev.set(global_key::parse(&key)); }
        });
    }
    {
        let lib_rc = lib.clone();
        let persist_rc = persist.clone();
        let weak = window.as_weak();
        #[cfg(windows)]
        let global_play = global_play.clone();
        #[cfg(windows)]
        let global_next = global_next.clone();
        #[cfg(windows)]
        let global_prev = global_prev.clone();
        window.on_hotkey_clear(move |action| {
            let action = action.to_string();
            lib_rc.borrow_mut().hotkeys.remove(&action);
            persist_rc();
            if let Some(w) = weak.upgrade() {
                match action.as_str() {
                    "play" => w.set_hotkey_play("".into()),
                    "next" => w.set_hotkey_next("".into()),
                    "prev" => w.set_hotkey_prev("".into()),
                    _ => {}
                }
            }
            #[cfg(windows)]
            if action == "play" {
                global_play.set(None);
            }
            #[cfg(windows)]
            if action == "next" { global_next.set(None); }
            #[cfg(windows)]
            if action == "prev" { global_prev.set(None); }
        });
    }

    {
        let persist = persist.clone();
        window.window().on_close_requested(move || {
            persist();
            let (reply, done) = std::sync::mpsc::channel();
            if save_tx.send(SaveRequest::Flush(reply)).is_ok() {
                let _ = done.recv_timeout(std::time::Duration::from_secs(2));
            }
            slint::CloseRequestResponse::HideWindow
        });
    }

    window.run()
}

// ── Канал к потоку SoundCloud ────────────────────────────────────────────────
enum ScCmd {
    Search(String),
    Wave(u64, String),
    Source(String),
    ByLink(String),
}

enum ScEvent {
    Results(String, Vec<soundcloud::ScTrack>),
    Wave(u64, Result<Vec<soundcloud::ScTrack>, String>),
    Source(String, Result<soundcloud::ScPlaylist, String>),
    /// Трек разрешён и готов к стриму (поиск/выбор или прямая ссылка).
    Ready(Vec<soundcloud::ScTrack>),
    Playlist(soundcloud::ScPlaylist),
    Error(String),
}

thread_local! {
    static SC_CMD: RefCell<std::sync::mpsc::Sender<ScCmd>> =
        RefCell::new(std::sync::mpsc::channel().0);
}

