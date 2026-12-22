use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

type Slot<T> = Arc<Mutex<Option<T>>>;
pub struct Cache<T>(Mutex<Vec<(String, Instant, Slot<T>)>>, usize);

impl<T: Clone> Cache<T> {
    pub const fn new() -> Self { Self::with_capacity(48) }
    pub const fn with_capacity(capacity: usize) -> Self { Self(Mutex::new(Vec::new()), capacity) }

    pub fn get(&self, key: &str, load: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        let slot = {
            let mut list = self.0.lock().unwrap();
            list.retain(|(_, at, _)| at.elapsed() < Duration::from_secs(180));
            if let Some((_, _, value)) = list.iter().find(|e| e.0 == key) {
                value.clone()
            } else {
                if list.len() >= self.1.max(1) { list.remove(0); }
                let value = Arc::new(Mutex::new(None));
                list.push((key.into(), Instant::now(), value.clone()));
                value
            }
        };
        // Only callers requesting the same resource wait for this download.
        let mut data = slot.lock().unwrap();
        if let Some(value) = data.as_ref() { return Ok(value.clone()); }
        let value = load()?;
        *data = Some(value.clone());
        Ok(value)
    }
}

#[test]
fn retries_errors_and_reuses_preloaded_bytes() {
    let cache = Cache::new();
    assert!(cache.get("a", || Err("offline".into())).is_err());
    cache.get("a", || Ok(42)).unwrap();
    assert_eq!(cache.get("a", || panic!("duplicate request")), Ok(42));
}
