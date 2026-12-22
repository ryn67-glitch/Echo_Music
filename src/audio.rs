use std::fs::File;
use std::collections::VecDeque;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rodio::source::SeekError;
use rodio::{ChannelCount, Decoder, OutputStreamBuilder, SampleRate, Sink, Source};
use cpal::traits::{DeviceTrait, HostTrait};

pub const EQ_FREQS: [f32; 3] = [100.0, 1000.0, 10_000.0];
const DEFAULT_VOLUME: f32 = 0.8;
const EQ_MIN_DB: f32 = -18.0;
const EQ_MAX_DB: f32 = 18.0;

pub fn output_devices() -> Vec<String> {
    let mut names = Vec::new();
    if let Ok(devices) = cpal::default_host().output_devices() {
        for device in devices {
            if let Ok(name) = device.name() {
                if !names.contains(&name) { names.push(name); }
            }
        }
    }
    names
}

fn open_output(name: Option<&str>) -> Result<rodio::OutputStream, String> {
    let Some(name) = name else {
        return OutputStreamBuilder::open_default_stream().map_err(|e| e.to_string());
    };
    let devices = cpal::default_host().output_devices().map_err(|e| e.to_string())?;
    let device = devices.into_iter().find(|d| d.name().ok().as_deref() == Some(name))
        .ok_or_else(|| "Устройство не найдено".to_string())?;
    OutputStreamBuilder::from_device(device).and_then(|b| b.open_stream()).map_err(|e| e.to_string())
}

#[derive(Clone, Debug, PartialEq)]
pub enum Item { Local(PathBuf), Cloud(StreamRequest) }

fn neighbor(i: usize, n: usize, dir: Step) -> usize {
    match dir { Step::Next => (i + 1) % n, Step::Prev => (i + n - 1) % n }
}

#[test]
fn navigation_wraps_both_ways() {
    assert_eq!((neighbor(0, 3, Step::Prev), neighbor(2, 3, Step::Next)), (2, 0));
}

pub enum AudioCmd {
    Enqueue(Item),
    EnqueueWave(Item),
    ClearWave,
    PlayQueued(usize),
    RemoveQueued(usize),
    Start(Vec<Item>, usize),
    Play(PathBuf),
    /// Запуск по номеру в текущей очереди движка.
    PlayIndex(usize),
    /// Воспроизведение SoundCloud-трека без сохранения файла:
    /// HLS-сегменты стримятся, метаданные нужны только для подписи в UI.
    /// Вызывается из `AudioEngine::play_stream` (public API для UI).
    #[allow(dead_code)]
    PlayStream(StreamRequest),
    StreamReady(u64, StreamRequest, Result<(crate::hls::HlsStream, bool, Option<String>), String>),
    SeekReady(u64, u64, Duration, f32, Option<String>, Result<crate::hls::HlsStream, String>),
    LocalReady(u64, PathBuf, Option<usize>, Result<(Decoder<BufReader<File>>, f32), String>),
    TogglePause,
    SetVolume(f32),
    OutputDevice(Option<String>),
    Seek(f32, u64),
    /// Очередь меняется целиком; текущий трек по возможности сохраняется.
    Queue(Vec<PathBuf>),
    Next,
    Prev,
    Shuffle(bool),
    /// Эквалайзер в дБ: [bass 100 Гц, mid 1 кГц, treble 10 кГц], диапазон ±18 дБ.
    Eq([f32; 3]),
    Boost(bool),
}

/// Что показать в UI и какой трек открыть в сети.
#[derive(Clone, Debug, PartialEq)]
#[allow(dead_code)] // публичный контракт для main.rs (UI выбирает трек)
pub struct StreamRequest {
    pub id: u64,
    pub title: String,
    pub artist: String,
    pub permalink: String,
    pub duration_hint: f32,
}

impl StreamRequest {
    /// Из результата поиска SoundCloud: без аудио, только ссылка и метаданные.
    #[allow(dead_code)] // публичный контракт: UI вызывает при старте стрима
    pub fn from_track(track: &crate::soundcloud::ScTrack) -> Self {
        Self {
            id: track.id,
            title: track.title.clone(),
            artist: track.artist.clone(),
            permalink: track.permalink.clone(),
            duration_hint: track.duration_ms as f32 / 1000.0,
        }
    }

    /// Сохранённый в библиотеке трек — та же форма, что у `ScEntry`.
    #[allow(dead_code)]
    pub fn from_entry(entry: &crate::store::ScEntry) -> Self {
        Self {
            id: entry.id,
            title: entry.title.clone(),
            artist: entry.artist.clone(),
            permalink: entry.permalink.clone(),
            duration_hint: entry.duration_ms as f32 / 1000.0,
        }
    }

    /// Запись для библиотеки: ссылка + метаданные, `file` пустой.
    #[allow(dead_code)]
    pub fn to_entry(&self) -> crate::store::ScEntry {
        crate::store::ScEntry {
            id: self.id,
            title: self.title.clone(),
            artist: self.artist.clone(),
            duration_ms: (self.duration_hint.max(0.0) * 1000.0) as u64,
            permalink: self.permalink.clone(),
            artwork: None,
            file: None,
        }
    }
}

fn prepare_stream(req: &StreamRequest) -> Result<(crate::hls::HlsStream, bool, Option<String>), String> {
    let endpoints = crate::soundcloud::stream_endpoints(req.id)?;
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    if let Some(playlist) = endpoints.hls.as_deref() {
        match crate::hls::HlsStream::open(playlist, cancel.clone()) {
            Ok(stream) => return Ok((stream, false, Some(playlist.to_string()))),
            Err(error) if endpoints.progressive.is_none() => return Err(error),
            Err(_) => {}
        }
    }
    if let Some(url) = endpoints.progressive.as_deref() {
        return crate::hls::open_progressive(url, cancel, req.duration_hint)
            .map(|stream| (stream, true, None));
    }
    Err("SoundCloud не отдал доступный поток".into())
}

#[derive(Clone)]
pub struct AudioState {
    pub output_device: Option<String>,
    pub output_error: Option<String>,
    pub output_revision: u64,
    pub queued: Vec<Item>,
    pub track: Option<PathBuf>,
    pub paused: bool,
    pub playing: bool,
    pub position: f32,
    pub seek_done: u64,
    pub duration: f32,
    pub volume: f32,
    pub shuffle: bool,
    pub eq: [f32; 3],
    pub error: Option<String>,
    /// Подпись SoundCloud-трека, когда он играет из сети (файла на диске нет).
    pub stream_label: Option<String>,
    /// Идентификатор SoundCloud-трека в стриме (для сохранения в библиотеке).
    pub stream_id: Option<u64>,
}

pub struct AudioEngine {
    tx: Sender<AudioCmd>,
    pub state: Arc<Mutex<AudioState>>,
}

impl AudioEngine {
    pub fn new() -> (AudioEngine, Receiver<PathBuf>) {
        let (tx, rx) = channel::<AudioCmd>();
        let (track_tx, track_rx) = channel::<PathBuf>();
        let state = Arc::new(Mutex::new(AudioState {
            output_device: None,
            output_error: None,
            output_revision: 0,
            queued: Vec::new(),
            track: None,
            paused: false,
            playing: false,
            position: 0.0,
            seek_done: 0,
            duration: 0.0,
            volume: DEFAULT_VOLUME,
            shuffle: false,
            eq: [0.0; 3],
            error: None,
            stream_label: None,
            stream_id: None,
        }));
        let shared = state.clone();
        let worker_tx = tx.clone();
        std::thread::Builder::new()
            .name("echo-audio".into())
            .spawn(move || worker(rx, worker_tx, shared, track_tx))
            .expect("не удалось запустить поток аудио");
        (AudioEngine { tx, state }, track_rx)
    }

    pub fn send(&self, cmd: AudioCmd) {
        let _ = self.tx.send(cmd);
    }

    /// Клон канала для фоновых интеграций (например, глобальных хоткеев).
    pub fn command_sender(&self) -> Sender<AudioCmd> {
        self.tx.clone()
    }

    /// Воспроизводит SoundCloud-трек из сети без сохранения файла.
    /// Это единственный вызов, который нужен `main.rs`, чтобы стримить трек.
    #[allow(dead_code)]
    pub fn play_stream(&self, request: StreamRequest) {
        self.send(AudioCmd::PlayStream(request));
    }

    /// Подпись SoundCloud-трека, который сейчас играет из сети, если есть.
    #[allow(dead_code)]
    pub fn stream_now_playing(&self) -> Option<(u64, String)> {
        let st = self.state.lock().ok()?;
        let id = st.stream_id?;
        let label = st.stream_label.clone().unwrap_or_default();
        Some((id, label))
    }
}

/// Коэффициенты усиления хранятся как биты f32 в атомиках: аудиопоток читает их
/// без блокировок, UI пишет значения в любой момент.
type Gains = Arc<[AtomicU32; 3]>;

static EQ_TARGET: [AtomicU32; 3] = [
    AtomicU32::new(1.0f32.to_bits()),
    AtomicU32::new(1.0f32.to_bits()),
    AtomicU32::new(1.0f32.to_bits()),
];

static BEAT_LEVEL: AtomicU32 = AtomicU32::new(0);

pub fn beat_level() -> f32 {
    f32::from_bits(BEAT_LEVEL.load(Ordering::Relaxed))
}

// Measure bass transients in short windows on the audio thread.
struct BassPulse {
    alpha: f32,
    low: f32,
    low2: f32,
    average: f32,
    peak: f32,
    sum: f32,
    count: usize,
    window: usize,
    decimate: usize,
}

impl BassPulse {
    fn new(rate: u32) -> Self {
        let effective = (rate.max(8000) as f32) / 8.0;
        Self {
            alpha: 1.0 - (-std::f32::consts::TAU * 160.0 / effective).exp(),
            low: 0.0, low2: 0.0, average: 0.005, peak: 0.0, sum: 0.0,
            count: 0, window: (effective / 100.0).max(1.0) as usize, decimate: 0,
        }
    }

    fn sample(&mut self, x: f32) {
        self.decimate = (self.decimate + 1) % 8;
        if self.decimate != 0 { return; }
        self.low += self.alpha * (x - self.low);
        self.low2 += self.alpha * (self.low - self.low2);
        self.sum += self.low2.abs();
        self.count += 1;
        if self.count < self.window { return; }
        let energy = self.sum / self.count as f32;
        let onset = (energy / (self.average * 1.45).max(0.006) - 1.0).clamp(0.0, 1.0);
        self.average += (energy - self.average) * 0.12;
        self.peak = onset.max(self.peak * 0.76);
        BEAT_LEVEL.store(self.peak.to_bits(), Ordering::Relaxed);
        self.sum = 0.0;
        self.count = 0;
    }
}

#[test]
fn bass_pulse_responds_to_a_kick_and_decays() {
    let mut pulse = BassPulse::new(48_000);
    for i in 0..4_800 {
        pulse.sample((std::f32::consts::TAU * 80.0 * i as f32 / 48_000.0).sin() * 0.8);
    }
    let peak = pulse.peak;
    for _ in 0..48_000 { pulse.sample(0.0); }
    assert!(peak > 0.0);
    assert!(pulse.peak < peak);
}

struct Player {
    queued: VecDeque<(Item, bool)>,
    stream: rodio::OutputStream,
    sink: Option<Sink>,
    queue: Vec<PathBuf>,
    active: Vec<Item>,
    index: Option<usize>,
    shuffle: bool,
    stream_generation: u64,
    seek_generation: u64,
    command_tx: Sender<AudioCmd>,
    gains: Gains,
    boost: Arc<AtomicU32>,
    state: Arc<Mutex<AudioState>>,
    events: Sender<PathBuf>,
    /// Смещение после seek: позиция = offset + позиция сэмпла в Sink.
    offset: Duration,
    /// Текущий сетевой трек — нужен, чтобы перемотать его переоткрытием
    /// потока с нового места (у HLS нет произвольного доступа внутри сегмента).
    current_stream: Option<StreamRequest>,
    /// Progressive-поток можно перематывать через его локальный спул.
    stream_progressive: bool,
    hls_url: Option<String>,
}


fn worker(rx: Receiver<AudioCmd>, tx: Sender<AudioCmd>, state: Arc<Mutex<AudioState>>, events: Sender<PathBuf>) {
    let stream = match OutputStreamBuilder::open_default_stream() {
        Ok(s) => s,
        Err(e) => {
            state.lock().unwrap().error = Some(format!("аудиоустройство недоступно: {e}"));
            return;
        }
    };
    let mut player = Player {
        queued: VecDeque::new(),
        stream,
        sink: None,
        queue: Vec::new(),
        active: Vec::new(),
        index: None,
        shuffle: false,
        stream_generation: 0,
        seek_generation: 0,
        command_tx: tx,
        gains: Arc::new(std::array::from_fn(|i| {
            AtomicU32::new(EQ_TARGET[i].load(Ordering::Relaxed))
        })),
        boost: Arc::new(AtomicU32::new(1f32.to_bits())),
        state,
        events,
        offset: Duration::ZERO,
        current_stream: None,
        stream_progressive: false,
        hls_url: None,
    };

    loop {
        let timeout = if player.sink.as_ref().is_some_and(|sink| !sink.is_paused()) {
            Duration::from_millis(20)
        } else {
            Duration::from_millis(250)
        };
        match rx.recv_timeout(timeout) {
            Ok(cmd) => player.command(cmd),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }

        let ended = player.sink.as_ref().is_some_and(Sink::empty);
        if ended {
            player.stop_stale();
            if !player.step(Step::Next) {
                player.mark_finished();
            }
        } else if let Some(sink) = &player.sink {
            if !sink.is_paused() {
                let pos = player.offset.saturating_add(sink.get_pos()).as_secs_f32();
                let mut st = player.state.lock().unwrap();
                st.position = if st.duration > 0.0 { pos.min(st.duration) } else { pos };
                st.playing = true;
                st.paused = false;
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Step {
    Next,
    Prev,
}

impl Player {
    fn load_async(&mut self, path: PathBuf, index: Option<usize>) {
        self.stream_generation = self.stream_generation.wrapping_add(1);
        let generation = self.stream_generation;
        let tx = self.command_tx.clone();
        std::thread::Builder::new().name("echo-local-prepare".into()).spawn(move || {
            let result = File::open(&path).map_err(|e| format!("не открыть {}: {e}", path.display()))
                .and_then(|file| Decoder::try_from(file).map_err(|e| format!("не декодировать {}: {e}", path.display())))
                .map(|decoder| {
                    let duration = decoder.total_duration().unwrap_or_default().as_secs_f32();
                    (decoder, duration)
                });
            let _ = tx.send(AudioCmd::LocalReady(generation, path, index, result));
        }).ok();
    }


    fn sync_queued(&self) {
        self.state.lock().unwrap().queued = self.queued.iter().map(|(item, _)| item.clone()).collect();
    }

    fn play_queued(&mut self, index: usize) -> bool {
        let Some((item, _)) = self.queued.remove(index) else { return false };
        self.sync_queued();
        let saved_index = self.index;
        let ok = match item {
            Item::Local(path) => { self.load_async(path, saved_index); true }
            Item::Cloud(req) => { self.play_stream_async(req); true }
        };
        self.index = saved_index;
        ok
    }

    fn command(&mut self, cmd: AudioCmd) {
        match cmd {
            AudioCmd::OutputDevice(name) => self.change_output(name),
            AudioCmd::Enqueue(item) => {
                self.queued.push_back((item, false));
                self.sync_queued();
            }
            AudioCmd::EnqueueWave(item) => {
                self.queued.push_back((item, true));
                self.sync_queued();
            }
            AudioCmd::ClearWave => {
                self.queued.retain(|(_, wave)| !*wave);
                self.sync_queued();
            }
            AudioCmd::PlayQueued(index) => { self.play_queued(index); }
            AudioCmd::RemoveQueued(index) => {
                self.queued.remove(index);
                self.sync_queued();
            }
            AudioCmd::Start(items, i) => {
                if i >= items.len() { return; }
                self.active = items;
                self.play_item(i);
            }
            AudioCmd::Queue(files) => {
                if !self.active.is_empty() { self.queue = files; return; }
                let current = self.state.lock().unwrap().track.clone();
                self.index = current.and_then(|t| files.iter().position(|f| *f == t));
                self.queue = files;
            }
            AudioCmd::Play(path) => {
                self.stream_generation = self.stream_generation.wrapping_add(1);
                self.active.clear();
                let index = self.queue.iter().position(|f| *f == path);
                self.load_async(path, index);
            }
            AudioCmd::PlayIndex(idx) => {
                self.stream_generation = self.stream_generation.wrapping_add(1);
                self.active.clear();
                let Some(path) = self.queue.get(idx).cloned() else { return };
                self.load_async(path, Some(idx));
            }
            AudioCmd::PlayStream(req) => {
                self.active.clear();
                self.index = None;
                self.play_stream_async(req);
            }
            AudioCmd::StreamReady(generation, req, result) => {
                if generation == self.stream_generation {
                    match result {
                        Ok((stream, progressive, url)) => {
                            self.start_stream_sink(stream, &req, progressive);
                            self.hls_url = url;
                        }
                        Err(error) => self.set_error(format!("{}: {error}", req.title)),
                    }
                }
            }
            AudioCmd::SeekReady(seek_generation, stream_generation, pos, label_secs, url, result) => {
                if seek_generation == self.seek_generation && stream_generation == self.stream_generation {
                    match result {
                        Ok(stream) => {
                            self.hls_url = url;
                            self.install_seek(stream, pos, label_secs);
                        }
                        Err(error) => self.set_error(format!("перемотка: {error}")),
                    }
                }
            }
            AudioCmd::LocalReady(generation, path, index, result) => {
                if generation == self.stream_generation {
                    match result {
                        Ok((decoder, duration)) => {
                            self.start_local_sink(path, decoder, duration);
                            self.index = index;
                        }
                        Err(error) => self.set_error(error),
                    }
                }
            }
            AudioCmd::Next => {
                self.stream_generation = self.stream_generation.wrapping_add(1);
                self.step(Step::Next);
            }
            AudioCmd::Prev => {
                self.stream_generation = self.stream_generation.wrapping_add(1);
                self.step(Step::Prev);
            }
            AudioCmd::Shuffle(on) => {
                self.shuffle = on;
                self.state.lock().unwrap().shuffle = on;
            }
            AudioCmd::TogglePause => {
                if let Some(sink) = &self.sink {
                    if sink.is_paused() {
                        sink.play();
                    } else {
                        sink.pause();
                    }
                    let mut st = self.state.lock().unwrap();
                    st.paused = sink.is_paused();
                    st.playing = !st.paused;
                }
            }
            AudioCmd::SetVolume(v) => {
                if !v.is_finite() {
                    return;
                }
                let v = v.clamp(0.0, 1.0);
                if let Some(sink) = &self.sink {
                    sink.set_volume(v);
                }
                self.state.lock().unwrap().volume = v;
            }
            AudioCmd::Boost(on) => {
                let gain = if on { 10f32.powf(6.0 / 20.0) } else { 1.0 };
                self.boost.store(gain.to_bits(), Ordering::Relaxed);
            }
            AudioCmd::Eq(db) => {
                let mut eq = [0.0f32; 3];
                for (i, raw) in db.into_iter().enumerate() {
                    let value = if raw.is_finite() { raw.clamp(EQ_MIN_DB, EQ_MAX_DB) } else { 0.0 };
                    eq[i] = value;
                    let linear = 10f32.powf(value / 20.0).to_bits();
                    self.gains[i].store(linear, Ordering::Relaxed);
                    EQ_TARGET[i].store(linear, Ordering::Relaxed);
                }
                self.state.lock().unwrap().eq = eq;
            }
            AudioCmd::Seek(seconds, serial) => {
                self.seek(seconds);
                self.state.lock().unwrap().seek_done = serial;
            }
        }
    }

    fn change_output(&mut self, name: Option<String>) {
        self.seek_generation = self.seek_generation.wrapping_add(1);
        let fresh = match open_output(name.as_deref()) {
            Ok(stream) => stream,
            Err(error) => {
                let mut st = self.state.lock().unwrap();
                st.output_error = Some(error);
                st.output_revision = st.output_revision.wrapping_add(1);
                return;
            }
        };
        let (position, playing, paused, path) = {
            let st = self.state.lock().unwrap();
            (st.position, st.playing, st.paused, st.track.clone())
        };
        let old_stream = std::mem::replace(&mut self.stream, fresh);
        if playing || paused {
            let index = self.index;
            let ok = if let Some(req) = self.current_stream.clone() {
                self.play_stream(req)
            } else if let Some(path) = path {
                self.load(path)
            } else { true };
            self.index = index;
            if !ok {
                self.stream = old_stream;
                let mut st = self.state.lock().unwrap();
                st.output_error = Some("Не удалось восстановить воспроизведение".into());
                st.output_revision = st.output_revision.wrapping_add(1);
                return;
            }
            self.seek(position);
            if paused {
                if let Some(sink) = &self.sink { sink.pause(); }
                let mut st = self.state.lock().unwrap();
                st.paused = true;
                st.playing = false;
            }
        }
        drop(old_stream);
        let mut st = self.state.lock().unwrap();
        st.output_device = name;
        st.output_error = None;
        st.output_revision = st.output_revision.wrapping_add(1);
    }

    /// Перемотка. Для локального файла — seek источника в Sink, для
    /// сетевого потока — переоткрытие HLS с нужного места.
    fn seek(&mut self, seconds: f32) {
        if !seconds.is_finite() {
            return;
        }
        let clamp = {
            let st = self.state.lock().unwrap();
            if st.duration > 0.0 { seconds.clamp(0.0, st.duration) } else { seconds.max(0.0) }
        };
        let Ok(pos) = Duration::try_from_secs_f32(clamp) else { return };

        if self.current_stream.is_some() && !self.stream_progressive {
            self.seek_stream(pos, clamp);
            return;
        }

        let Some(sink) = &self.sink else { return };
        match sink.try_seek(pos) {
            Ok(()) => {
                self.offset = Duration::ZERO;
                let mut st = self.state.lock().unwrap();
                st.position = clamp;
                st.error = None;
            }
            Err(e) => self.set_error(format!("не удалось перемотать: {e}")),
        }
    }

    /// Подготавливает сетевой seek в фоне, чтобы скачивание сегмента не
    /// блокировало команды плеера и интерфейс.
    fn seek_stream(&mut self, pos: Duration, label_secs: f32) {
        let Some(req) = self.current_stream.clone() else { return };
        self.seek_generation = self.seek_generation.wrapping_add(1);
        let seek_generation = self.seek_generation;
        let stream_generation = self.stream_generation;
        let cached_url = self.hls_url.clone();
        let tx = self.command_tx.clone();
        let _ = std::thread::Builder::new().name("echo-hls-seek".into()).spawn(move || {
            let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let result = (|| {
                let playlist = match cached_url {
                    Some(url) => url,
                    None => crate::soundcloud::stream_endpoints(req.id)?
                        .hls.ok_or_else(|| "HLS-поток недоступен".to_string())?,
                };
                crate::hls::HlsStream::open_at(&playlist, cancel, pos).map(|stream| (playlist, stream))
            })();
            let (url, stream) = match result {
                Ok((url, stream)) => (Some(url), Ok(stream)),
                Err(error) => (None, Err(error)),
            };
            let _ = tx.send(AudioCmd::SeekReady(seek_generation, stream_generation, pos, label_secs, url, stream));
        });
    }

    fn install_seek(&mut self, fresh: crate::hls::HlsStream, pos: Duration, label_secs: f32) {
        let (volume, paused) = {
            let state = self.state.lock().unwrap();
            (state.volume, state.paused)
        };
        let sink = Sink::connect_new(self.stream.mixer());
        sink.set_volume(volume);
        if paused {
            sink.pause();
        }
        sink.append(Equalizer::new(fresh, self.gains.clone(), self.boost.clone()));
        if let Some(old) = self.sink.replace(sink) {
            old.stop();
        }
        self.offset = pos;

        let mut st = self.state.lock().unwrap();
        st.position = label_secs;
        st.error = None;
    }

    fn stop_stale(&mut self) {
        if let Some(sink) = self.sink.take() {
            sink.stop();
        }
    }

    fn mark_finished(&mut self) {
        let mut st = self.state.lock().unwrap();
        st.position = st.duration;
        st.playing = false;
        st.paused = false;
    }

    /// Следующий/предыдущий трек; двигаемся только к соседям внутри списка.
    fn play_item(&mut self, i: usize) -> bool {
        let n = self.active.len();
        let mut ids = Vec::new();
        for dir in [Step::Next, Step::Prev] {
            let j = neighbor(i, n, dir);
            if let Item::Cloud(req) = &self.active[j] {
                if j != i && !ids.contains(&req.id) { ids.push(req.id); }
            }
        }
        crate::hls::prepare(ids);
        let ok = match self.active[i].clone() {
            Item::Cloud(req) => { self.play_stream_async(req); true }
            Item::Local(path) => { self.load_async(path, Some(i)); true }
        };
        self.index = Some(i);
        ok
    }

    fn step(&mut self, dir: Step) -> bool {
        // Пока играет запущенный список (избранное, плейлист или подборка),
        // кнопка «Следующий» перемещается внутри него. Отложенная очередь
        // используется после ручного одиночного воспроизведения.
        if dir == Step::Next && self.active.is_empty() {
            while !self.queued.is_empty() {
                if self.play_queued(0) { return true; }
            }
        }
        let n = if self.active.is_empty() { self.queue.len() } else { self.active.len() };
        if n == 0 {
            return false;
        }
        let current = self.index.filter(|&i| i < n).or_else(|| {
            let state = self.state.lock().unwrap();
            if !self.active.is_empty() {
                self.active.iter().position(|item| match item {
                    Item::Local(path) => state.track.as_ref() == Some(path),
                    Item::Cloud(req) => state.stream_id == Some(req.id),
                })
            } else {
                state.track.as_ref().and_then(|path| self.queue.iter().position(|p| p == path))
            }
        });
        let Some(current) = current else { return false };

        let order: Vec<usize> = if self.shuffle {
            let mut all: Vec<usize> = (0..n).filter(|&i| i != current).collect();
            fastrand::shuffle(&mut all);
            all
        } else {
            match dir {
                Step::Next => (current + 1..n).collect(),
                Step::Prev => (0..current).rev().collect(),
            }
        };

        for idx in order {
            if !self.active.is_empty() {
                if self.play_item(idx) { return true; }
                continue;
            }
            let path = self.queue[idx].clone();
            self.index = Some(idx);
            self.load_async(path, Some(idx));
            return true;
        }

        let mut st = self.state.lock().unwrap();
        if st.error.is_none() {
            st.error = Some("ни один трек из очереди не открывается".into());
        }
        drop(st);
        false
    }

    /// Воспроизводит SoundCloud-трек из сети: сначала незашифрованный HLS
    /// (сегментами, окно вперёд), при его отсутствии — progressive mp3.
    /// Файл в библиотеку не пишется.
    fn play_stream(&mut self, req: StreamRequest) -> bool {
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let endpoints = match crate::soundcloud::stream_endpoints(req.id) {
            Ok(e) => e,
            Err(e) => {
                self.set_error(format!("{}: {e}", req.title));
                return false;
            }
        };

        if let Some(playlist) = endpoints.hls.as_deref() {
            match crate::hls::HlsStream::open(playlist, cancel.clone()) {
                Ok(stream) => {
                    self.start_stream_sink(stream, &req, false);
                    self.hls_url = Some(playlist.to_owned());
                    return true;
                }
                Err(e) => {
                    if endpoints.progressive.is_none() {
                        self.set_error(format!("{}: {e}", req.title));
                        return false;
                    }
                }
            }
        }

        if let Some(direct) = endpoints.progressive.as_deref() {
            match crate::hls::open_progressive(direct, cancel.clone(), req.duration_hint) {
                Ok(stream) => { self.start_stream_sink(stream, &req, true); return true; }
                Err(e) => self.set_error(format!("{}: {e}", req.title)),
            }
        }
        false
    }

    fn play_stream_async(&mut self, req: StreamRequest) {
        self.stream_generation = self.stream_generation.wrapping_add(1);
        let generation = self.stream_generation;
        let tx = self.command_tx.clone();
        std::thread::Builder::new().name("echo-stream-prepare".into()).spawn(move || {
            let result = prepare_stream(&req);
            let _ = tx.send(AudioCmd::StreamReady(generation, req, result));
        }).ok();
    }

    /// `progressive` — поток целиком лежит в спуле, поэтому его можно
    /// перематывать через `Sink::try_seek`; HLS перематывается переоткрытием.
    fn start_stream_sink(&mut self, stream: crate::hls::HlsStream, req: &StreamRequest, progressive: bool) {
        let volume = self.state.lock().unwrap().volume;
        let total = stream.estimated();
        let sink = Sink::connect_new(self.stream.mixer());
        sink.set_volume(volume);
        sink.append(Equalizer::new(stream, self.gains.clone(), self.boost.clone()));
        if let Some(old) = self.sink.replace(sink) {
            old.stop();
        }
        self.offset = Duration::ZERO;
        self.index = None;
        self.current_stream = Some(req.clone());
        self.stream_progressive = progressive;

        let label = if req.artist.is_empty() {
            req.title.clone()
        } else {
            format!("{} — {}", req.artist, req.title)
        };
        let mut st = self.state.lock().unwrap();
        st.track = None;
        st.stream_label = Some(label);
        st.stream_id = Some(req.id);
        st.position = 0.0;
        st.duration = if total > Duration::ZERO {
            total.as_secs_f32()
        } else {
            req.duration_hint.max(0.0)
        };
        st.paused = false;
        st.playing = true;
        st.error = None;
        drop(st);

        let _ = self.events.send(PathBuf::new());
    }

    fn load(&mut self, path: PathBuf) -> bool {
        let file = match File::open(&path) {
            Ok(f) => f,
            Err(e) => {
                self.set_error(format!("не открыть {}: {e}", path.display()));
                return false;
            }
        };
        let decoder = match Decoder::try_from(file) {
            Ok(d) => d,
            Err(e) => {
                self.set_error(format!("не декодировать {}: {e}", path.display()));
                return false;
            }
        };

        let duration = decoder.total_duration().unwrap_or_default().as_secs_f32();
        self.start_local_sink(path, decoder, duration);
        true
    }

    fn start_local_sink(&mut self, path: PathBuf, decoder: Decoder<BufReader<File>>, duration: f32) {
        let volume = self.state.lock().unwrap().volume;

        let sink = Sink::connect_new(self.stream.mixer());
        sink.set_volume(volume);
        sink.append(Equalizer::new(decoder, self.gains.clone(), self.boost.clone()));
        if let Some(old) = self.sink.replace(sink) {
            old.stop();
        }
        self.offset = Duration::ZERO;
        self.current_stream = None;
        self.stream_progressive = false;

        let mut st = self.state.lock().unwrap();
        st.track = Some(path.clone());
        st.position = 0.0;
        st.duration = duration;
        st.stream_label = None;
        st.stream_id = None;
        st.paused = false;
        st.playing = true;
        st.error = None;
        drop(st);

        let _ = self.events.send(path);
    }

    fn set_error(&self, msg: String) {
        if let Ok(mut st) = self.state.lock() {
            st.error = Some(msg);
        }
    }
}

/// Трёхполосный эквалайзер на биквадах RBJ:
/// low-shelf 100 Гц, peaking (Q≈0.9) 1 кГц, high-shelf 10 кГц.
struct Equalizer<S> {
    inner: S,
    gains: Gains,
    /// Множитель усиления сверх эквалайзера (1.0 = без усиления).
    boost: Arc<AtomicU32>,
    gain: f32,
    current: [f32; 3],
    coeffs: [[f32; 5]; 3],
    state: Vec<[[f32; 4]; 3]>,
    channel: usize,
    pulse: BassPulse,
}

#[derive(Clone, Copy)]
struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
}

impl Biquad {
    fn process(&self, s: &mut [f32; 4], x: f32) -> f32 {
        let y = self.b0 * x + s[0];
        s[0] = self.b1 * x - self.a1 * y + s[1];
        s[1] = self.b2 * x - self.a2 * y;
        y
    }
}

fn low_shelf(rate: f32, freq: f32, gain_db: f32) -> Biquad {
    let a = 10f32.powf(gain_db / 40.0);
    let w = std::f32::consts::TAU * freq / rate;
    let (sn, cs) = (w.sin(), w.cos());
    let alpha = sn / 2.0 * (2.0f32).sqrt();
    let tsa = 2.0 * a.sqrt() * alpha;

    let b0 = a * ((a + 1.0) - (a - 1.0) * cs + tsa);
    let b1 = 2.0 * a * ((a - 1.0) - (a + 1.0) * cs);
    let b2 = a * ((a + 1.0) - (a - 1.0) * cs - tsa);
    let a0 = (a + 1.0) + (a - 1.0) * cs + tsa;
    let a1 = -2.0 * ((a - 1.0) + (a + 1.0) * cs);
    let a2 = (a + 1.0) + (a - 1.0) * cs - tsa;
    Biquad { b0: b0 / a0, b1: b1 / a0, b2: b2 / a0, a1: a1 / a0, a2: a2 / a0 }
}

fn high_shelf(rate: f32, freq: f32, gain_db: f32) -> Biquad {
    let a = 10f32.powf(gain_db / 40.0);
    let w = std::f32::consts::TAU * freq / rate;
    let (sn, cs) = (w.sin(), w.cos());
    let alpha = sn / 2.0 * (2.0f32).sqrt();
    let tsa = 2.0 * a.sqrt() * alpha;

    let b0 = a * ((a + 1.0) + (a - 1.0) * cs + tsa);
    let b1 = -2.0 * a * ((a - 1.0) + (a + 1.0) * cs);
    let b2 = a * ((a + 1.0) + (a - 1.0) * cs - tsa);
    let a0 = (a + 1.0) - (a - 1.0) * cs + tsa;
    let a1 = 2.0 * ((a - 1.0) - (a + 1.0) * cs);
    let a2 = (a + 1.0) - (a - 1.0) * cs - tsa;
    Biquad { b0: b0 / a0, b1: b1 / a0, b2: b2 / a0, a1: a1 / a0, a2: a2 / a0 }
}

fn peaking(rate: f32, freq: f32, gain_db: f32, q: f32) -> Biquad {
    let a = 10f32.powf(gain_db / 40.0);
    let w = std::f32::consts::TAU * freq / rate;
    let (sn, cs) = (w.sin(), w.cos());
    let alpha = sn / (2.0 * q);

    let b0 = 1.0 + alpha * a;
    let b1 = -2.0 * cs;
    let b2 = 1.0 - alpha * a;
    let a0 = 1.0 + alpha / a;
    let a1 = -2.0 * cs;
    let a2 = 1.0 - alpha / a;
    Biquad { b0: b0 / a0, b1: b1 / a0, b2: b2 / a0, a1: a1 / a0, a2: a2 / a0 }
}

fn build_bands(rate: f32, db: [f32; 3]) -> [Biquad; 3] {
    [
        low_shelf(rate, EQ_FREQS[0], db[0]),
        peaking(rate, EQ_FREQS[1], db[1], 0.9),
        high_shelf(rate, EQ_FREQS[2], db[2]),
    ]
}

impl<S: Source> Equalizer<S> {
    fn new(inner: S, gains: Gains, boost: Arc<AtomicU32>) -> Self {
        let rate = inner.sample_rate().max(1) as f32;
        let db = read_db(&gains);
        let bands = build_bands(rate, db);
        let coeffs = bands.map(|b| [b.b0, b.b1, b.b2, b.a1, b.a2]);
        let state = vec![[[0.0f32; 4]; 3]; inner.channels().max(1) as usize];
        let gain = f32::from_bits(boost.load(Ordering::Relaxed));
        Self { inner, gains, boost, gain, current: db, coeffs, state, channel: 0, pulse: BassPulse::new(rate as u32) }
    }

    fn rebuild(&mut self, db: [f32; 3]) {
        let rate = self.inner.sample_rate().max(1) as f32;
        let bands = build_bands(rate, db);
        self.coeffs = bands.map(|b| [b.b0, b.b1, b.b2, b.a1, b.a2]);
        self.current = db;
    }
}

fn read_db(gains: &Gains) -> [f32; 3] {
    std::array::from_fn(|i| {
        let linear = f32::from_bits(gains[i].load(Ordering::Relaxed));
        20.0 * linear.max(1e-6).log10()
    })
}

impl<S: Source> Iterator for Equalizer<S> {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        let x = self.inner.next()?;

        // Раз в кадр подтягиваем коэффициенты к цели — плавно, без щелчков.
        if self.channel == 0 {
            self.pulse.sample(x);
            let gain = f32::from_bits(self.boost.load(Ordering::Relaxed));
            self.gain = if (gain - self.gain).abs() < 0.0001 { gain } else { self.gain + (gain - self.gain) * 0.005 };
            let target = read_db(&self.gains);
            let delta = (0..3).map(|i| (target[i] - self.current[i]).abs()).fold(0.0, f32::max);
            if delta > 0.05 {
                let blended = std::array::from_fn(|i| self.current[i] + (target[i] - self.current[i]) * 0.08);
                self.rebuild(blended);
            }
        }

        let m = &mut self.state[self.channel];
        let mut y = x;
        for i in 0..3 {
            let c = self.coeffs[i];
            let band = Biquad { b0: c[0], b1: c[1], b2: c[2], a1: c[3], a2: c[4] };
            y = band.process(&mut m[i], y);
        }
        // Ручное усиление: множитель живёт в атомике и меняется из UI.
        let out = boost_sample(y, self.gain);
        self.channel = (self.channel + 1) % self.state.len();
        Some(out)
    }
}

fn boost_sample(y: f32, gain: f32) -> f32 {
    if !y.is_finite() { return 0.0; }
    if gain == 1.0 { return y; }
    let x = y * gain;
    if x.abs() <= 0.85 { return x; }
    x.signum() * (0.85 + 0.15 * ((x.abs() - 0.85) / 0.15).tanh())
}

#[test]
fn manual_gain_preserves_bypass_and_limits_peaks() {
    assert_eq!(boost_sample(1.2, 1.0), 1.2);
    assert_eq!(boost_sample(0.2, 2.0), 0.4);
    assert!((-1.0..-0.85).contains(&boost_sample(-0.95, 2.0)));
    assert_eq!(boost_sample(f32::NAN, 2.0), 0.0);
}

impl<S: Source> Source for Equalizer<S> {
    fn current_span_len(&self) -> Option<usize> {
        self.inner.current_span_len()
    }
    fn channels(&self) -> ChannelCount {
        self.inner.channels()
    }
    fn sample_rate(&self) -> SampleRate {
        self.inner.sample_rate()
    }
    fn total_duration(&self) -> Option<Duration> {
        self.inner.total_duration()
    }
    fn try_seek(&mut self, pos: Duration) -> Result<(), SeekError> {
        for ch in &mut self.state {
            *ch = [[0.0; 4]; 3];
        }
        self.channel = 0;
        self.pulse = BassPulse::new(self.inner.sample_rate());
        BEAT_LEVEL.store(0, Ordering::Relaxed);
        self.inner.try_seek(pos)
    }
}

pub const SUPPORTED: &[&str] = &[
    "mp3", "flac", "wav", "ogg", "opus", "m4a", "aac", "wma", "aiff", "aif",
];

pub fn is_audio(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| SUPPORTED.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

#[allow(dead_code)]
pub fn audio_file_input(path: &Path) -> rodio::Decoder<BufReader<File>> {
    let f = File::open(path).expect("audio_file_input: файл не открыть");
    Decoder::new(BufReader::new(f)).expect("audio_file_input: не декодировать")
}
