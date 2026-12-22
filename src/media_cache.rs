use slint::{Image, Rgba8Pixel, SharedPixelBuffer};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};

#[derive(Clone, Default)]
pub struct Media {
    pub duration: Option<f32>,
    pub cover: Option<Image>,
}

struct Loaded {
    path: PathBuf,
    duration: Option<f32>,
    pixels: Option<(u32, u32, Vec<u8>)>,
}

struct Cache {
    requests: Sender<Job>,
    results: Receiver<Loaded>,
    pending: HashSet<PathBuf>,
    entries: HashMap<PathBuf, (Media, u64)>,
    clock: u64,
}
enum Job { Audio(PathBuf), PriorityAudio(PathBuf), Picture(PathBuf) }

fn read_picture(path: PathBuf) -> Loaded {
    let pixels = (|| {
        let image = image::open(&path).ok()?.thumbnail(192, 192).to_rgba8();
        Some((image.width(), image.height(), image.into_raw()))
    })();
    Loaded { path, duration: None, pixels }
}

fn read_media(path: PathBuf) -> Loaded {
    use rodio::{Decoder, Source};
    use symphonia::core::formats::FormatOptions;
    use symphonia::core::io::MediaSourceStream;
    use symphonia::core::meta::MetadataOptions;
    use symphonia::core::probe::Hint;
    let duration = std::fs::File::open(&path).ok()
        .and_then(|file| Decoder::try_from(file).ok())
        .and_then(|decoder| decoder.total_duration().map(|d| d.as_secs_f32()));
    let pixels = (|| {
        let file = std::fs::File::open(&path).ok()?;
        let stream = MediaSourceStream::new(Box::new(file), Default::default());
        let mut hint = Hint::new();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) { hint.with_extension(ext); }
        let mut probe = symphonia::default::get_probe()
            .format(&hint, stream, &FormatOptions::default(), &MetadataOptions::default()).ok()?;
        let picture = probe.format.metadata().skip_to_latest()
            .and_then(|m| m.visuals().first().map(|v| v.data.to_vec()))
            .or_else(|| probe.metadata.get().and_then(|mut m| m.skip_to_latest()
                .and_then(|r| r.visuals().first().map(|v| v.data.to_vec()))))?;
        let image = image::load_from_memory(&picture).ok()?.thumbnail(192, 192).to_rgba8();
        Some((image.width(), image.height(), image.into_raw()))
    })();
    Loaded { path, duration, pixels }
}

impl Cache {
    fn new() -> Self {
        let (requests, jobs) = mpsc::channel::<Job>();
        let (sender, results) = mpsc::sync_channel(4);
        std::thread::Builder::new().name("echo-metadata".into()).spawn(move || {
            let mut queue = std::collections::VecDeque::new();
            loop {
                if queue.is_empty() {
                    let Ok(job) = jobs.recv() else { break };
                    queue.push_back(job);
                }
                for job in jobs.try_iter() {
                    if let Job::PriorityAudio(path) = &job {
                        queue.retain(|queued| !matches!(queued, Job::Audio(p) | Job::PriorityAudio(p) if p == path));
                        queue.push_front(job);
                    } else { queue.push_back(job); }
                }
                let Some(job) = queue.pop_front() else { continue };
                let result = match job {
                    Job::Audio(path) | Job::PriorityAudio(path) => read_media(path),
                    Job::Picture(path) => read_picture(path),
                };
                if sender.send(result).is_err() { break; }
            }
        }).expect("metadata worker");
        Self { requests, results, pending: HashSet::new(), entries: HashMap::new(), clock: 0 }
    }
}

thread_local! {
    static CACHE: RefCell<Cache> = RefCell::new(Cache::new());
}

/// Never reads audio files on the UI thread.
pub fn get(path: &Path) -> Media {
    request(path, false)
}

pub fn picture(path: &Path) -> Option<Image> {
    request(path, true).cover
}

pub fn prioritize(path: &Path) {
    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if !cache.entries.contains_key(path) {
            cache.pending.insert(path.to_owned());
            let _ = cache.requests.send(Job::PriorityAudio(path.to_owned()));
        }
    });
}

fn request(path: &Path, picture: bool) -> Media {
    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        cache.clock = cache.clock.wrapping_add(1);
        let now = cache.clock;
        if let Some((media, touched)) = cache.entries.get_mut(path) {
            *touched = now;
            return media.clone();
        }
        if cache.pending.insert(path.to_owned()) {
            let job = if picture { Job::Picture(path.to_owned()) } else { Job::Audio(path.to_owned()) };
            let _ = cache.requests.send(job);
        }
        Media::default()
    })
}

pub fn invalidate(path: &Path) {
    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        cache.entries.remove(path);
        cache.pending.remove(path);
    });
}

/// Bound the amount of image creation and model work per UI tick.
pub fn poll() -> Vec<PathBuf> {
    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        let mut changed = Vec::new();
        for loaded in cache.results.try_iter().take(24).collect::<Vec<_>>() {
            let cover = loaded.pixels.and_then(|(w, h, bytes)| {
                let buffer = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&bytes, w, h);
                Some(Image::from_rgba8(buffer))
            });
            cache.pending.remove(&loaded.path);
            changed.push(loaded.path.clone());
            if cache.entries.len() >= 512 && !cache.entries.contains_key(&loaded.path) {
                if let Some(oldest) = cache.entries.iter().min_by_key(|(_, (_, touched))| *touched)
                    .map(|(path, _)| path.clone()) {
                    cache.entries.remove(&oldest);
                }
            }
            cache.clock = cache.clock.wrapping_add(1);
            let now = cache.clock;
            cache.entries.insert(loaded.path, (Media { duration: loaded.duration, cover }, now));
        }
        changed
    })
}
