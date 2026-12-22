//! Воспроизведение HLS-сегментов SoundCloud без сохранения аудио в библиотеку.
//!
//! Берём только незашифрованный HLS: api-v2 отдаёт плейлист, каждый сегмент —
//! обычный `https`-mp3/aac. Сегменты качаются по одному в спул
//! (`%TEMP%\Echo\hls\*.part`) и удаляются сразу после декодирования, поэтому
//! на диске живёт только текущий сегмент — не вся песня. Плейлисты с
//! `#EXT-X-KEY` отклоняются: обход DRM не делается.

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use rodio::Source;

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/128.0 Safari/537.36";
/// Ответ с плейлистом маленький — большой таймаут тут только вредит.
const MANIFEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Сегмент длинный: `timeout_read` в ureq — общий лимит на всё тело,
/// поэтому он должен покрывать сегмент с запасом (у SoundCloud ~10 с звука).
const SEGMENT_TIMEOUT: Duration = Duration::from_secs(90);

fn agent(timeout: Duration) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(timeout)
        .user_agent(UA)
        .build()
}

fn fetch_text(agent: &ureq::Agent, url: &str) -> Result<String, String> {
    static LISTS: crate::warm::Cache<String> = crate::warm::Cache::new();
    LISTS.get(url, || request_text(agent, url))
}

fn request_text(agent: &ureq::Agent, url: &str) -> Result<String, String> {
    agent
        .get(url)
        .call()
        .map_err(|e| format!("HLS: {e}"))?
        .into_string()
        .map_err(|e| format!("HLS текст: {e}"))
}

fn is_master(text: &str) -> bool {
    text.contains("#EXT-X-STREAM-INF")
}

fn variant_url(base: &str, text: &str) -> Option<String> {
    let mut lines = text.lines().map(str::trim);
    while let Some(line) = lines.next() {
        if line.starts_with("#EXT-X-STREAM-INF") {
            for next in lines.by_ref() {
                if !next.is_empty() && !next.starts_with('#') {
                    return Some(join_url(base, next));
                }
            }
        }
    }
    None
}

/// Разбирает строки плейлиста в сегменты с длительностью из `#EXTINF` и
/// накопленным смещением от начала трека. Без `#EXTINF` у каждого сегмента
/// перемотка невозможна — честное время неизвестно, поэтому отказ.
fn parse_segments(base: &str, text: &str) -> Result<Vec<Segment>, String> {
    let mut out: Vec<Segment> = Vec::new();
    let mut pending: Option<f64> = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXTINF:") {
            let value = rest.split(',').next().unwrap_or("").trim();
            pending = value.parse::<f64>().ok().filter(|s| s.is_finite() && *s > 0.0);
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        let Some(secs) = pending.take() else {
            return Err("HLS: сегмент без #EXTINF — длительность неизвестна".into());
        };
        let start = out.last().map(|prev: &Segment| prev.start + prev.len).unwrap_or(0.0);
        out.push(Segment { url: join_url(base, line), start, len: secs });
    }
    Ok(out)
}

/// Ищет сегмент, в котором лежит `target`, и смещение внутрь него.
fn locate_segment(segments: &[Segment], target: Duration) -> Result<(usize, Duration), String> {
    let secs = target.as_secs_f64();
    for (idx, seg) in segments.iter().enumerate() {
        if secs < seg.start + seg.len || idx + 1 == segments.len() {
            if secs >= seg.start + seg.len {
                return Err("HLS: перемотка за конец плейлиста".into());
            }
            let intra = match Duration::try_from_secs_f64(secs - seg.start) {
                Ok(d) => d,
                Err(_) => return Err("HLS: некорректная цель перемотки".into()),
            };
            return Ok((idx, intra));
        }
    }
    Err("HLS: перемотка за конец плейлиста".into())
}

/// `#EXT-X-MAP:URI="init.mp4"` — заголовок fMP4 с `moov`. Без него декодер не
/// узнает формат фрагментов `.m4s`, поэтому его скачиваем и ставим в начало
/// каждого сегмента.
fn init_segment_url(base: &str, text: &str) -> Option<String> {
    for line in text.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("#EXT-X-MAP:") else {
            continue;
        };
        let start = rest.find("URI=\"")? + 5;
        let tail = &rest[start..];
        let end = tail.find('"')?;
        return Some(join_url(base, &tail[..end]));
    }
    None
}

fn join_url(base: &str, rel: &str) -> String {
    if rel.starts_with("http://") || rel.starts_with("https://") {
        return rel.to_string();
    }
    let Some(scheme_end) = base.find("://") else { return rel.to_string() };
    let origin_end = base[scheme_end + 3..]
        .find('/')
        .map(|j| scheme_end + 3 + j)
        .unwrap_or(base.len());
    let origin = &base[..origin_end];
    if rel.starts_with('/') {
        return format!("{origin}{rel}");
    }
    let dir_end = base.rfind('/').map(|i| i + 1).unwrap_or(base.len());
    format!("{}{rel}", &base[..dir_end])
}

#[derive(Clone, Debug)]
struct Segment {
    url: String,
    start: f64,
    len: f64,
}

fn spool_stem() -> String {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("hls_{stamp:x}_{:08x}", fastrand::u32(..))
}

fn segment_path(dir: &std::path::Path, careful: &str, index: usize) -> PathBuf {
    dir.join(format!("{careful}_{index:05}.part"))
}

fn download_segment(agent: &ureq::Agent, url: &str, path: &PathBuf) -> Result<u64, String> {
    let resp = agent
        .get(url)
        .set("Accept", "*/*")
        .call()
        .map_err(|e| format!("сегмент: {e}"))?;
    let mut reader = resp.into_reader();
    let mut file = std::fs::File::create(path).map_err(|e| format!("спул: {e}"))?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            // Таймаут на хвосте сегмента: то, что уже пришло, — валидный кусок.
            Err(e) if matches!(e.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock) => break,
            Err(e) => return Err(format!("сегмент: {e}")),
        };
        file.write_all(&buf[..n]).map_err(|e| format!("спул: {e}"))?;
        total += n as u64;
    }
    file.flush().ok();
    Ok(total)
}

/// Качает один фрагмент и, если плеер фрагментированный (`#EXT-X-MAP`),
/// дописывает `init.mp4` в его начало: `moov` с описанием дорожки обязан
/// стоять до самих сэмплов.
fn download_fragment(
    agent: &ureq::Agent,
    url: &str,
    path: &PathBuf,
    init: Option<&[u8]>,
) -> Result<u64, String> {
    let body = fragment(agent, url)?;
    let head = init.unwrap_or_default();
    let mut file = std::fs::File::create(path).map_err(|e| e.to_string())?;
    file.write_all(head).and_then(|_| file.write_all(&body)).map_err(|e| e.to_string())?;
    Ok((head.len() + body.len()) as u64)
}

fn fragment(client: &ureq::Agent, url: &str) -> Result<Arc<[u8]>, String> {
    static PARTS: crate::warm::Cache<Arc<[u8]>> = crate::warm::Cache::with_capacity(4);
    PARTS.get(url, || {
        let response = client.get(url).set("Accept", "*/*").call().map_err(|e| e.to_string())?;
        let mut bytes = Vec::new();
        response.into_reader().read_to_end(&mut bytes).map_err(|e| e.to_string())?;
        if bytes.is_empty() { return Err("Пустой сегмент".into()); }
        Ok(bytes.into())
    })
}

fn preload(id: u64) -> Result<(), String> {
    let Some(mut url) = crate::soundcloud::stream_endpoints(id)?.hls else { return Ok(()) };
    let client = agent(MANIFEST_TIMEOUT);
    let mut list = fetch_text(&client, &url)?;
    if is_master(&list) {
        url = variant_url(&url, &list).ok_or("Нет варианта HLS")?;
        list = fetch_text(&client, &url)?;
    }
    if list.contains("#EXT-X-KEY") { return Ok(()); }
    if let Some(init) = init_segment_url(&url, &list) { fragment(&client, &init)?; }
    if let Some(first) = parse_segments(&url, &list)?.first() { fragment(&client, &first.url)?; }
    Ok(())
}

pub fn prepare(ids: Vec<u64>) {
    static NEXT: std::sync::Mutex<Vec<u64>> = std::sync::Mutex::new(Vec::new());
    static ACTIVE: AtomicBool = AtomicBool::new(false);
    let mut queue = NEXT.lock().unwrap();
    *queue = ids.into_iter().rev().collect();
    if queue.is_empty() || ACTIVE.swap(true, Ordering::Relaxed) { return; }
    std::thread::spawn(|| loop {
        let mut queue = NEXT.lock().unwrap();
        let Some(id) = queue.pop() else {
            ACTIVE.store(false, Ordering::Relaxed);
            return;
        };
        drop(queue);
        let _ = preload(id);
    });
}

/// `Read + Seek` над готовым спул-файлом сегмента. Файл статичен, поэтому
/// перемотка честная — включая откат в начало во время пробы формата.
struct SegmentFile {
    file: std::fs::File,
}

impl Read for SegmentFile {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        self.file.read(out)
    }
}

impl Seek for SegmentFile {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.file.seek(pos)
    }
}

/// Плеер одного трека: сегменты качаются по одному, декодируются,
/// удаляются. Порядок и длина — по плейлисту.
pub struct HlsStream {
    cancel: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    /// Декодер открытого сейчас сегмента.
    current: Option<rodio::Decoder<SegmentFile>>,
    /// Путь открытого сейчас сегмента; удаляется при переходе к следующему.
    ready: Option<PathBuf>,
    /// Параметры потока (каналы, частота). Не меняются между сегментами.
    spec: Option<(u16, u32)>,
    /// Полная длительность по сумме `#EXTINF`; ноль, если плейлист не дал.
    duration: Duration,
    /// Абсолютное начало этого экземпляра потока.
    start: Duration,
    dir: PathBuf,
    stem: String,
    /// Пути, которые нужно удалить при остановке.
    spool: Vec<PathBuf>,
    /// Очередь готовых сегментов.
    next_segments: Option<Box<HlsStreamInner>>,
    /// Доступ к файлу progressive-потока без повторной загрузки.
    progressive: bool,
}

/// Состояние, которым воркер и плеер обмениваются через канал.
struct HlsStreamInner {
    ready: Receiver<(usize, PathBuf)>,
}

impl HlsStream {
    /// Открывает поток для трека. `cancel` — общий флаг отмены с плеером.
    pub fn open(playlist_url: &str, cancel: Arc<AtomicBool>) -> Result<HlsStream, String> {
        Self::open_at(playlist_url, cancel, Duration::ZERO)
    }

    pub fn open_at(playlist_url: &str, cancel: Arc<AtomicBool>, target: Duration) -> Result<HlsStream, String> {
        let manifest = agent(MANIFEST_TIMEOUT);
        let mut list_url = playlist_url.to_string();
        let mut list = fetch_text(&manifest, &list_url)?;

        if is_master(&list) {
            let Some(variant) = variant_url(&list_url, &list) else {
                return Err("HLS: мастер-плейлист без вариантов".into());
            };
            list_url = variant;
            list = fetch_text(&manifest, &list_url)?;
        }
        if list.contains("#EXT-X-KEY") {
            return Err("поток зашифрован (EXT-X-KEY): воспроизведение без сохранения недоступно".into());
        }

        let init_url = init_segment_url(&list_url, &list);
        let segments = parse_segments(&list_url, &list)?;
        if segments.is_empty() {
            return Err("HLS: в плейлисте нет сегментов".into());
        }
        let playlist_duration = segments.last().map(|s| s.start + s.len).unwrap_or(0.0);
        let duration = Duration::try_from_secs_f64(playlist_duration).map_err(|_| "HLS: неверная длительность")?;
        let (first_index, intra) = locate_segment(&segments, target)?;
        let first_len = segments[first_index].len;

        let dir = crate::store::hls_dir().ok_or("нет каталога для временных данных")?;
        std::fs::create_dir_all(&dir).ok();

        // fMP4-фрагменты без `init.mp4` не декодируются: там лежит `moov`.
        // Качаем один раз и запоминаем в памяти — он небольшой.
        let init_head = init_url.as_deref().map(|url| fragment(&manifest, url)).transpose()?;

        // Загружаем именно целевой сегмент: пропуск предыдущих допустим только
        // по EXTINF, а ошибка целевого сегмента не должна маскироваться.
        let fetch = agent(SEGMENT_TIMEOUT);
        let stem = spool_stem();
        if cancel.load(Ordering::Relaxed) {
            return Err("отменено".into());
        }
        let first_path = segment_path(&dir, &stem, first_index);
        match download_fragment(&fetch, &segments[first_index].url, &first_path, init_head.as_deref()) {
            Ok(size) if size > 0 => {}
            Ok(_) => {
                let _ = std::fs::remove_file(&first_path);
                return Err("HLS: пустой сегмент".into());
            }
            Err(e) => {
                let _ = std::fs::remove_file(&first_path);
                return Err(e);
            }
        }
        let spool = vec![first_path.clone()];

        // Формат определяет symphonia по заголовку: с `init.mp4` впереди это
        // fMP4/AAC, без него — обычный mp3. Хинт не задаём, чтобы не сбить.
        let mut decoder = match rodio::Decoder::builder()
            .with_data(SegmentFile {
                file: std::fs::File::open(&first_path).map_err(|e| format!("спул: {e}"))?,
            })
            .build()
        {
            Ok(d) => d,
            Err(e) => {
                let _ = std::fs::remove_file(&first_path);
                return Err(format!("HLS: не декодировать сегмент: {e}"));
            }
        };

        let spec = (decoder.channels(), decoder.sample_rate());
        let frames = (intra.as_secs_f64() * f64::from(spec.1)).floor() as u64;
        let samples = frames.saturating_mul(u64::from(spec.0));
        for _ in 0..samples {
            if cancel.load(Ordering::Relaxed) {
                drop(decoder);
                let _ = std::fs::remove_file(&first_path);
                return Err("отменено".into());
            }
            if decoder.next().is_none() {
                drop(decoder);
                let _ = std::fs::remove_file(&first_path);
                return Err(format!("HLS: сегмент короче указанного EXTINF ({first_len:.3} с)"));
            }
        }
        let mut stream = HlsStream {
            cancel: cancel.clone(),
            worker: None,
            current: Some(decoder),
            ready: Some(first_path),
            spec: Some(spec),
            duration,
            start: target,
            dir,
            stem,
            spool,
            next_segments: None,
            progressive: false,
        };
        // Воркер принадлежит только этому экземпляру. Не используем общий
        // флаг отмены другого источника при замене sink.
        // Keep only a small playback buffer on disk. The downloader waits
        // when the player has not consumed the prefetched segments.
        let (ready_tx, ready_rx) = sync_channel(2);
        let rest = segments[first_index + 1..].to_vec();
        let worker_cancel = cancel.clone();
        let worker_stem = format!("{}b", stream.stem);
        let worker_dir = stream.dir.clone();
        let worker = std::thread::Builder::new()
            .name("echo-hls".into())
            .spawn(move || {
                let fetch = agent(SEGMENT_TIMEOUT);
                for (k, segment) in rest.iter().enumerate() {
                    if worker_cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    let path = segment_path(&worker_dir, &worker_stem, k);
                    match download_fragment(&fetch, &segment.url, &path, init_head.as_deref()) {
                        Ok(size) if size > 0 => {
                            if ready_tx.send((k, path.clone())).is_err() {
                                let _ = std::fs::remove_file(&path);
                                break;
                            }
                        }
                        _ => {
                            let _ = std::fs::remove_file(&path);
                            break;
                        }
                    }
                }
            })
            .map_err(|e| format!("поток HLS: {e}"))?;
        stream.worker = Some(worker);
        stream.next_segments = Some(Box::new(HlsStreamInner { ready: ready_rx }));
        Ok(stream)
    }

    pub fn estimated(&self) -> Duration {
        self.duration
    }

    /// Переключает текущий декодер на следующий готовый сегмент.
    /// Битый сегмент выкидывается, а не остаётся в голове очереди; если
    /// очередь кончилась и загрузчик закончил — возвращает `false`.
    ///
    /// Ожидание ограничено `cancel`; закрытие канала означает конец потока.
    fn advance(&mut self) -> bool {
        let Some(inner) = self.next_segments.as_ref() else { return false };
        loop {
            if self.cancel.load(Ordering::Relaxed) {
                break;
            }
            match inner.ready.recv_timeout(Duration::from_millis(200)) {
                Ok((_k, path)) => {
                    let Ok(file) = std::fs::File::open(&path) else {
                        let _ = std::fs::remove_file(&path);
                        continue;
                    };
                    match rodio::Decoder::builder()
                        .with_data(SegmentFile { file })
                        .build()
                    {
                        Ok(decoder) => {
                            // Windows cannot remove a segment while its decoder
                            // still holds the file open.
                            self.current = None;
                            if let Some(old) = self.ready.take() {
                                let _ = std::fs::remove_file(&old);
                            }
                            self.current = Some(decoder);
                            self.ready = Some(path);
                            return true;
                        }
                        Err(_) => {
                            let _ = std::fs::remove_file(&path);
                        }
                    }
                }
                // Отправляющая сторона живёт в воркере: канал закрывается,
                // только когда воркер завершился, поэтому `Timeout` без
                // сегмента не означает конец потока.
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        self.current = None;
        if let Some(old) = self.ready.take() {
            let _ = std::fs::remove_file(&old);
        }
        self.next_segments = None;
        false
    }

}

impl Drop for HlsStream {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        let worker = self.worker.take();
        let dir = self.dir.clone();
        let stem = self.stem.clone();
        self.current = None;
        // Unblock a downloader waiting to send into the bounded buffer.
        self.next_segments = None;
        let paths = std::mem::take(&mut self.spool);
        let ready = self.ready.take();
        // Never join the downloader from the mixer callback.
        let _ = std::thread::Builder::new().name("hls-cleanup".into()).spawn(move || {
        if let Some(t) = worker { let _ = t.join(); }
        for path in paths.into_iter().chain(ready) { let _ = std::fs::remove_file(path); }
        // Воркер мог успеть положить сегмент уже после stop(): подчищаем по префиксу.
        for prefix in [format!("{stem}_"), format!("{stem}b_")] {
            if let Ok(entries) = std::fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    if entry.file_name().to_string_lossy().starts_with(&prefix) {
                        let _ = std::fs::remove_file(entry.path());
                    }
                }
            }
        }
        });
    }
}

impl Iterator for HlsStream {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        loop {
            if let Some(decoder) = self.current.as_mut() {
                if let Some(sample) = decoder.next() {
                    return Some(if sample.is_finite() { sample } else { 0.0 });
                }
            }
            if !self.advance() {
                return None;
            }
        }
    }
}

impl Source for HlsStream {
    fn current_span_len(&self) -> Option<usize> {
        None
    }
    fn channels(&self) -> rodio::ChannelCount {
        self.spec.map(|s| s.0).filter(|c| *c > 0).unwrap_or(2)
    }
    fn sample_rate(&self) -> rodio::SampleRate {
        self.spec.map(|s| s.1).filter(|r| *r > 0).unwrap_or(44_100)
    }
    fn total_duration(&self) -> Option<Duration> {
        if self.duration > Duration::ZERO {
            Some(self.duration.saturating_sub(self.start))
        } else {
            None
        }
    }
    fn try_seek(&mut self, pos: Duration) -> Result<(), rodio::source::SeekError> {
        if self.progressive {
            if let Some(decoder) = self.current.as_mut() {
                return decoder.try_seek(pos);
            }
        }
        Err(rodio::source::SeekError::NotSupported {
            underlying_source: "HlsStream",
        })
    }
}

#[cfg(test)]
mod seek_tests {
    use super::*;

    const PLAYLIST: &str = "#EXTM3U\n#EXTINF:2.5,\na.mp3\n#EXTINF:3.0,\nb.mp3\n#EXTINF:1.5,\nc.mp3\n#EXT-X-ENDLIST\n";

    #[test]
    fn selects_segment_and_intra_segment_offset() {
        let segments = parse_segments("https://example.test/list.m3u8", PLAYLIST).unwrap();
        assert_eq!(locate_segment(&segments, Duration::from_secs_f64(3.25)).unwrap(), (1, Duration::from_secs_f64(0.75)));
        assert_eq!(locate_segment(&segments, Duration::from_secs_f64(2.5)).unwrap(), (1, Duration::ZERO));
        assert_eq!(locate_segment(&segments, Duration::ZERO).unwrap(), (0, Duration::ZERO));
    }

    #[test]
    fn rejects_end_and_incomplete_timing() {
        let segments = parse_segments("https://example.test/list.m3u8", PLAYLIST).unwrap();
        assert!(locate_segment(&segments, Duration::from_secs(7)).is_err());
        assert!(parse_segments("https://example.test/list.m3u8", "#EXTM3U\na.mp3\n").is_err());
    }
}

/// Запасной путь: progressive mp3 одним ответом. Качаем в тот же временный
/// спул, что и HLS-сегменты, и удаляем после чтения; в библиотеку файл не
/// попадает. `hint` — длительность из метаданных SoundCloud.
pub fn open_progressive(url: &str, cancel: Arc<AtomicBool>, hint: f32) -> Result<HlsStream, String> {
    let fetch = agent(SEGMENT_TIMEOUT);
    let dir = crate::store::hls_dir().ok_or("нет каталога для временных данных")?;
    std::fs::create_dir_all(&dir).ok();
    let stem = spool_stem();
    let path = dir.join(format!("{stem}_00000.part"));

    if cancel.load(Ordering::Relaxed) {
        return Err("отменено".into());
    }
    let size = download_segment(&fetch, url, &path)?;
    if size == 0 {
        let _ = std::fs::remove_file(&path);
        return Err("пустой прогрессивный поток".into());
    }

    let file = std::fs::File::open(&path).map_err(|e| format!("спул: {e}"))?;
    let decoder = rodio::Decoder::builder()
        .with_data(SegmentFile { file })
        .with_hint("mp3")
        .build()
        .map_err(|e| {
            let _ = std::fs::remove_file(&path);
            format!("HLS: не декодировать прогрессивный поток: {e}")
        })?;

    let spec = (decoder.channels(), decoder.sample_rate());
    let total = decoder
        .total_duration()
        .filter(|d| *d > Duration::ZERO)
        .unwrap_or_else(|| Duration::from_secs_f32(hint.max(0.0)));
    Ok(HlsStream {
        cancel,
        worker: None,
        current: Some(decoder),
        ready: Some(path.clone()),
        spec: Some(spec),
        duration: total,
        start: Duration::ZERO,
        dir,
        stem,
        spool: vec![path],
        next_segments: None,
        progressive: true,
    })
}
