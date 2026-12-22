//! Поиск и воспроизведение с SoundCloud без API-ключей и без скачивания:
//! 1. вытаскиваем публичный `client_id` из HTML soundcloud.com,
//! 2. через `api-v2` ищем треки и достаём `transcodings`,
//! 3. для воспроизведения берём незашифрованный HLS(mp3) — он стримится сегментами,
//!    progressive (один mp3) используется как запасной прямой URL.
//! Скачивание в библиотеку — только явное действие пользователя.

use std::path::PathBuf;
use std::time::Duration;

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/128.0 Safari/537.36";

#[derive(Clone, Debug)]
#[allow(dead_code)] // permalink/artwork пригодятся для обложек и повторных загрузок
pub struct ScTrack {
    pub id: u64,
    pub title: String,
    pub artist: String,
    pub duration_ms: u64,
    pub permalink: String,
    pub artwork: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ScPlaylist {
    pub id: u64,
    pub title: String,
    pub permalink: String,
    pub tracks: Vec<ScTrack>,
}

impl ScTrack {
    #[allow(dead_code)]
    pub fn label(&self) -> String {
        if self.artist.is_empty() {
            self.title.clone()
        } else {
            format!("{} — {}", self.artist, self.title)
        }
    }

    pub fn duration_label(&self) -> String {
        let s = self.duration_ms / 1000;
        format!("{:02}:{:02}", s / 60, s % 60)
    }
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(12))
        .timeout_read(Duration::from_secs(20))
        .user_agent(UA)
        .build()
}

/// Публичный `client_id`, который SoundCloud отдаёт прямо в HTML.
pub fn client_id() -> Result<String, String> {
    static CLIENT_ID: crate::warm::Cache<String> = crate::warm::Cache::new();
    CLIENT_ID.get("public-client-id", || client_id_uncached())
}

fn client_id_uncached() -> Result<String, String> {
    let text = agent()
        .get("https://soundcloud.com/")
        .call()
        .map_err(|e| format!("soundcloud недоступен: {e}"))?
        .into_string()
        .map_err(|e| format!("пустой ответ soundcloud: {e}"))?;

    // Текущая страница несёт id в гидрации: {"hydratable":"apiClient","data":{"id":"..."}}.
    if let Some(i) = text.find("\"hydratable\":\"apiClient\"") {
        let rest = &text[i..];
        if let Some(j) = rest.find("\"id\":\"") {
            let id: String = rest[j + 6..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                .collect();
            if id.len() >= 20 {
                return Ok(id);
            }
        }
    }

    // В старых версиях страницы script src содержит client_id как параметр.
    for pat in ["client_id=", "client_id:\\\""] {
        if let Some(i) = text.find(pat) {
            let rest = &text[i + pat.len()..];
            let quote = rest.chars().next().filter(|c| *c == '"' || *c == '\'').map(|c| c as u8 as char);
            let skip = if quote.is_some() { 1 } else { 0 };
            let id: String = rest[skip..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                .collect();
            if id.len() >= 20 {
                return Ok(id);
            }
        }
    }

    // Запасной путь: ищем в подгружаемых бандлах.
    for src in extract_scripts(&text) {
        if !src.starts_with("http") || !src.contains("sndcdn") {
            continue;
        }
        let Ok(js) = agent().get(&src).call() else { continue };
        let Ok(js) = js.into_string() else { continue };
        if let Some(i) = js.find("client_id=") {
            let rest = &js[i + 10..];
            let id: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                .collect();
            if id.len() >= 20 {
                return Ok(id);
            }
        }
    }

    Err("не удалось получить client_id SoundCloud".into())
}

fn extract_scripts(html: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = html;
    while let Some(i) = rest.find("src=\"") {
        let tail = &rest[i + 5..];
        let Some(j) = tail.find('"') else { break };
        let url = &tail[..j];
        if url.contains("sndcdn.com/assets") {
            let full = if url.starts_with("//") { format!("https:{url}") } else { url.to_string() };
            out.push(full);
        }
        rest = &tail[j..];
    }
    out
}

fn api_get(agent: &ureq::Agent, url: &str) -> Result<serde_json::Value, String> {
    let body = agent
        .get(url)
        .call()
        .map_err(|e| format!("soundcloud api: {e}"))?
        .into_string()
        .map_err(|e| format!("soundcloud api тело: {e}"))?;
    serde_json::from_str(&body).map_err(|e| format!("разбор ответа soundcloud: {e}"))
}

pub fn search(query: &str, limit: usize) -> Result<Vec<ScTrack>, String> {
    let cid = client_id()?;
    let agent = agent();
    let url = format!(
        "https://api-v2.soundcloud.com/search/tracks?q={}&client_id={}&limit={}&offset=0",
        urlencode(query),
        cid,
        limit
    );
    let json = api_get(&agent, &url)?;
    let collection = json
        .get("collection")
        .and_then(|c| c.as_array())
        .ok_or("пустой ответ поиска")?;

    let mut out = Vec::new();
    for item in collection {
        let Some(id) = item.get("id").and_then(|v| v.as_u64()) else { continue };
        let title = item.get("title").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let artist = item
            .get("user")
            .and_then(|u| u.get("username"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let duration_ms = item.get("full_duration").and_then(|v| v.as_u64()).unwrap_or(0);
        let permalink = item.get("permalink_url").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let artwork = item
            .get("artwork_url")
            .and_then(|v| v.as_str())
            .map(|s| s.replace("-large", "-t500x500"));
        out.push(ScTrack { id, title, artist, duration_ms, permalink, artwork });
    }
    Ok(out)
}

/// Загружает публичный плейлист SoundCloud по ссылке или URL из результата.
pub fn resolve_playlist(link: &str) -> Result<ScPlaylist, String> {
    let link = track_link(link).ok_or("это не ссылка SoundCloud")?;
    let cid = client_id()?;
    let http = agent();
    let json = api_get(&http, &format!("https://api-v2.soundcloud.com/resolve?url={}&client_id={}", urlencode(&link), cid))?;
    if json["kind"] != "playlist" && json["kind"] != "system-playlist" { return Err("Нужна ссылка на плейлист SoundCloud".into()); }
    let title = json.get("title").and_then(|v| v.as_str()).unwrap_or("Плейлист SoundCloud").to_string();
    let playlist_id = json.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
    let mut tracks = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut page = Some(json);

    // Большие плейлисты SoundCloud приходят страницами через next_href.
    // Загружаем все страницы, иначе импорт обрывается на первой порции.
    while let Some(current) = page.take() {
        if let Some(items) = current.get("tracks").and_then(|v| v.as_array()) {
            for item in items {
                let Some(id) = item.get("id").and_then(|v| v.as_u64()) else { continue };
                if !seen.insert(id) { continue; }
                tracks.push(ScTrack {
                    id,
                    title: item.get("title").and_then(|v| v.as_str()).unwrap_or("").into(),
                    artist: item.get("user").and_then(|u| u.get("username")).and_then(|v| v.as_str()).unwrap_or("").into(),
                    duration_ms: item.get("full_duration").and_then(|v| v.as_u64()).unwrap_or(0),
                    permalink: item.get("permalink_url").and_then(|v| v.as_str()).unwrap_or("").into(),
                    artwork: item.get("artwork_url").and_then(|v| v.as_str()).map(|s| s.replace("-large", "-t500x500")),
                });
            }
        }
        let next = current.get("next_href").and_then(|v| v.as_str()).map(str::to_string);
        page = next.filter(|url| !url.is_empty()).map(|url| {
            let url = if url.contains("client_id=") { url } else {
                format!("{}{}client_id={}", url, if url.contains('?') { "&" } else { "?" }, cid)
            };
            // Ошибка отдельной страницы не ломает уже загруженные страницы.
            api_get(&http, &url).ok()
        }).flatten();
    }
    if tracks.is_empty() { return Err("у плейлиста нет доступных треков".into()); }
    // В страницах SoundCloud после первых записей иногда приходят упрощённые
    // ссылки-треки без title/user/artwork. Разрешаем такие записи отдельно,
    // иначе в Echo они показываются как пустые строки с заглушкой обложки.
    for track in &mut tracks {
        if track.title.trim().is_empty() || track.artist.trim().is_empty() || track.artwork.is_none() {
            if !track.permalink.is_empty() {
                if let Ok(full) = resolve_url(&track.permalink) {
                    if track.title.trim().is_empty() { track.title = full.title; }
                    if track.artist.trim().is_empty() { track.artist = full.artist; }
                    if track.duration_ms == 0 { track.duration_ms = full.duration_ms; }
                    if track.artwork.is_none() { track.artwork = full.artwork; }
                    if track.permalink.is_empty() { track.permalink = full.permalink; }
                }
            }
        }
    }
    Ok(ScPlaylist { id: playlist_id, title, permalink: link, tracks })
}

/// Куда стримить: HLS сегментами — приоритет, progressive — запасной прямой mp3.
#[derive(Clone, Debug)]
pub struct StreamEndpoints {
    pub hls: Option<String>,
    pub progressive: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Protocol {
    Hls,
    Progressive,
}

fn protocol(raw: &serde_json::Value) -> Option<Protocol> {
    let proto = raw.get("format").and_then(|f| f.get("protocol")).and_then(|p| p.as_str());
    // mime_type не фильтруем: api-v2 отдаёт `audio/mpeg` не для всех вариантов,
    // а формат сегмента всё равно определяет symphonia по заголовку.
    match proto {
        Some("hls") => Some(Protocol::Hls),
        Some("progressive") => Some(Protocol::Progressive),
        _ => None,
    }
}

/// Запрашивает у transcoding-эндпоинта настоящий URL потока.
fn resolve_transcoding(agent: &ureq::Agent, endpoint: &str, cid: &str) -> Result<String, String> {
    let sep = if endpoint.contains('?') { '&' } else { '?' };
    let json = api_get(agent, &format!("{endpoint}{sep}client_id={cid}"))?;
    let url = json
        .get("url")
        .and_then(|v| v.as_str())
        .ok_or("soundcloud не отдал прямой url")?;
    if url.contains("encrypted") {
        return Err("поток помечен как зашифрованный".into());
    }
    Ok(url.to_string())
}

/// Возвращает незашифрованные эндпоинты трека: HLS(mp3) предпочтительно.
/// Зашифрованные варианты (`protected`/DRM-транскодинги) пропускаются без обхода.
pub fn stream_endpoints(track_id: u64) -> Result<StreamEndpoints, String> {
    static LINKS: crate::warm::Cache<StreamEndpoints> = crate::warm::Cache::new();
    LINKS.get(&track_id.to_string(), || request_endpoints(track_id))
}

fn request_endpoints(track_id: u64) -> Result<StreamEndpoints, String> {
    let cid = client_id()?;
    let agent = agent();
    let url = format!("https://api-v2.soundcloud.com/tracks/{track_id}?client_id={cid}");
    let track = api_get(&agent, &url)?;

    if track.get("policy").and_then(|p| p.as_str()) == Some("BLOCK") {
        return Err("трек недоступен для воспроизведения".into());
    }
    if track.get("streamable").and_then(|s| s.as_bool()) == Some(false) {
        return Err("автор запретил стриминг этого трека".into());
    }

    let transcodings = track
        .get("media")
        .and_then(|m| m.get("transcodings"))
        .and_then(|t| t.as_array())
        .ok_or("у трека нет стримов")?;

    let encrypted = |tr: &serde_json::Value| {
        tr.get("preset").and_then(|p| p.as_str()).is_some_and(|p| p.contains("protected"))
            || tr.get("is_legacy_transcoding").and_then(|v| v.as_bool()).unwrap_or(false)
    };

    let mut hls: Option<&serde_json::Value> = None;
    let mut progressive: Option<&serde_json::Value> = None;
    for tr in transcodings {
        if encrypted(tr) {
            continue;
        }
        match protocol(tr) {
            Some(Protocol::Hls) if hls.is_none() => hls = Some(tr),
            Some(Protocol::Progressive) if progressive.is_none() => progressive = Some(tr),
            _ => {}
        }
    }

    let mut out = StreamEndpoints { hls: None, progressive: None };
    let mut last_err: Option<String> = None;
    if let Some(tr) = hls {
        if let Some(endpoint) = tr.get("url").and_then(|v| v.as_str()) {
            match resolve_transcoding(&agent, endpoint, &cid) {
                Ok(u) => out.hls = Some(u),
                Err(e) => last_err = Some(format!("hls: {e}")),
            }
        }
    }
    if let Some(tr) = progressive {
        if let Some(endpoint) = tr.get("url").and_then(|v| v.as_str()) {
            match resolve_transcoding(&agent, endpoint, &cid) {
                Ok(u) => out.progressive = Some(u),
                Err(e) => last_err = Some(format!("progressive: {e}")),
            }
        }
    }
    if out.hls.is_none() && out.progressive.is_none() {
        return Err(match last_err {
            Some(e) => format!("нет незашифрованного стрима ({e})"),
            None => "нет незашифрованного стрима (возможно, трек под защитой)".into(),
        });
    }
    Ok(out)
}

/// Прямой mp3-URL (только progressive — для явного кэширования файла).
#[allow(dead_code)] // публичный API: явное скачивание в библиотеку
pub fn progressive_url(track_id: u64) -> Result<String, String> {
    let endpoints = stream_endpoints(track_id)?;
    endpoints
        .progressive
        .or(endpoints.hls)
        .ok_or_else(|| "у трека нет прямого mp3".into())
}

/// Явное скачивание трека в библиотеку — только по запросу пользователя.
#[allow(dead_code)] // вызывается из UI, когда пользователь просит сохранить файл
pub fn download(track: &ScTrack, progress: &dyn Fn(f32)) -> Result<PathBuf, String> {
    let endpoints = stream_endpoints(track.id)?;
    let direct = endpoints
        .progressive
        .ok_or("у трека нет progressive-потока для явного кэширования mp3")?;
    let dir = crate::store::ensure_tracks_dir().ok_or("нет каталога библиотеки")?;

    let safe: String = format!("{} - {}", track.artist, track.title)
        .chars()
        .map(|c| if c.is_alphanumeric() || c == ' ' || c == '-' || c == '_' { c } else { ' ' })
        .collect();
    let stem: String = safe.split_whitespace().collect::<Vec<_>>().join(" ");
    let stem: String = stem.chars().take(70).collect();
    let name = if stem.is_empty() { format!("sc_{}", track.id) } else { stem };
    let dst = dir.join(format!("{name}.mp3"));

    let resp = agent()
        .get(&direct)
        .call()
        .map_err(|e| format!("скачивание: {e}"))?;
    let total = resp
        .header("content-length")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);

    let tmp = dst.with_extension("mp3.part");
    let mut file = std::fs::File::create(&tmp).map_err(|e| format!("файл: {e}"))?;
    let mut reader = resp.into_reader();
    let mut buf = [0u8; 64 * 1024];
    let mut done: u64 = 0;
    use std::io::{Read, Write};
    loop {
        let n = reader.read(&mut buf).map_err(|e| format!("поток: {e}"))?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n]).map_err(|e| format!("запись: {e}"))?;
        done += n as u64;
        if total > 0 {
            progress((done as f32 / total as f32).clamp(0.0, 1.0));
        }
    }
    file.flush().ok();
    drop(file);
    std::fs::rename(&tmp, &dst).map_err(|e| format!("переименование: {e}"))?;
    progress(1.0);
    Ok(dst)
}

#[test]
fn shared_links() {
    assert_eq!(track_link("Слушай https://m.soundcloud.com/a/b/?si=foo").as_deref(), Some("https://soundcloud.com/a/b"));
    assert_eq!(track_link("on.soundcloud.com/AbC").as_deref(), Some("https://on.soundcloud.com/AbC"));
    assert_eq!(track_link("https://notsoundcloud.com/a/b"), None);
}

pub fn track_link(text: &str) -> Option<String> {
    text.split_whitespace().find_map(|s| {
        let s = s.trim_matches(['<','>','"','(',')',',']);
        let s = s.strip_prefix("https://").or_else(|| s.strip_prefix("http://")).unwrap_or(s);
        let (host, path) = s.split_once('/')?;
        let domain = match host.to_ascii_lowercase().as_str() {
            "soundcloud.com" | "m.soundcloud.com" | "www.soundcloud.com" => "soundcloud.com",
            "on.soundcloud.com" => "on.soundcloud.com",
            _ => return None,
        };
        let path = path.split(['?', '#']).next()?.trim_end_matches('/');
        (!path.is_empty()).then(|| format!("https://{domain}/{path}"))
    })
}

/// Трек по ссылке вида `https://soundcloud.com/artist/track`.
pub fn resolve_url(link: &str) -> Result<ScTrack, String> {
    let link = track_link(link).ok_or("это не ссылка SoundCloud")?;
    let cid = client_id()?;
    let agent = agent();

    // Сначала резолвим короткие ссылки (on.soundcloud.com).
    let mut page = link.to_string();
    if link.starts_with("https://on.soundcloud.com/") {
        let resp = agent.get(&link).call().map_err(|e| format!("короткая ссылка: {e}"))?;
        page = track_link(resp.get_url()).ok_or("Не удалось раскрыть короткую ссылку")?;
    }

    let encoded = urlencode(&page);
    let json = api_get(
        &agent,
        &format!("https://api-v2.soundcloud.com/resolve?url={encoded}&client_id={cid}"),
    )?;

    if json["kind"] != "track" { return Err("Нужна ссылка на отдельный трек".into()); }
    let id = json.get("id").and_then(|v| v.as_u64()).ok_or("трек не найден")?;
    let title = json.get("title").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let artist = json
        .get("user")
        .and_then(|u| u.get("username"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let duration_ms = json.get("full_duration").and_then(|v| v.as_u64()).unwrap_or(0);
    let artwork = json.get("artwork_url").and_then(|v| v.as_str()).map(|s| s.to_string());

    Ok(ScTrack { id, title, artist, duration_ms, permalink: page, artwork })
}

fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.as_bytes() {
        match *b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(*b as char),
            b' ' => out.push_str("%20"),
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}
