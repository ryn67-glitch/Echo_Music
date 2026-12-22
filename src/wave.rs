use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct HeardTracker {
    last: Option<(u64, Instant, bool)>,
    seconds: f32,
    marked: bool,
}

impl HeardTracker {
    pub fn observe(&mut self, id: Option<u64>, playing: bool, duration: f32, now: Instant) -> Option<u64> {
        let Some(id) = id else { *self = Self::default(); return None };
        match self.last {
            Some((previous, at, was_playing)) if previous == id => {
                if playing && was_playing {
                    self.seconds += now.saturating_duration_since(at).min(Duration::from_millis(250)).as_secs_f32();
                }
            }
            _ => { self.seconds = 0.0; self.marked = false; }
        }
        self.last = Some((id, now, playing));
        let threshold = if duration.is_finite() && duration > 0.0 {
            (duration * 0.5).clamp(1.0, 30.0)
        } else { 30.0 };
        if !self.marked && self.seconds >= threshold {
            self.marked = true;
            Some(id)
        } else { None }
    }
}

#[derive(Default)]
pub struct Wave {
    pub active: bool,
    pub generation: u64,
    pub pending: bool,
    pub seeds: Vec<String>,
    pub cursor: usize,
    pub seen: HashSet<u64>,
    pub owned: HashSet<u64>,
    pub tracks: HashMap<u64, crate::soundcloud::ScTrack>,
    pub source_pool: Vec<crate::soundcloud::ScTrack>,
    pub first: Option<u64>,
    pub started: bool,
    pub requested_at: Option<Instant>,
    pub misses: usize,
    pub heard: HeardTracker,
}

impl Wave {
    pub fn stop(&mut self) -> Vec<u64> {
        let owned = self.owned.iter().copied().collect();
        let generation = self.generation.wrapping_add(1);
        *self = Self { generation, ..Self::default() };
        owned
    }

    pub fn next_query(&mut self) -> Option<String> {
        if self.seeds.is_empty() || self.pending || !self.active { return None; }
        let query = self.seeds[self.cursor % self.seeds.len()].clone();
        self.cursor = self.cursor.wrapping_add(1);
        self.pending = true;
        Some(query)
    }
}

#[test]
fn rotates_seeds_and_ignores_stopped_requests() {
    let mut wave = Wave { active: true, seeds: vec!["a".into(), "b".into()], ..Default::default() };
    assert_eq!(wave.next_query().as_deref(), Some("a"));
    assert!(wave.next_query().is_none());
    wave.pending = false;
    assert_eq!(wave.next_query().as_deref(), Some("b"));
    wave.owned.insert(7);
    assert_eq!(wave.stop(), vec![7]);
    assert!(!wave.active);
    assert_eq!(wave.generation, 1);
}

#[test]
fn heard_counts_only_playing_time_and_marks_once() {
    let start = Instant::now();
    let mut tracker = HeardTracker::default();
    assert_eq!(tracker.observe(Some(7), true, 4.0, start), None);
    for i in 1..=5 {
        assert_eq!(tracker.observe(Some(7), true, 4.0, start + Duration::from_millis(i * 200)), None);
    }
    tracker.observe(Some(7), false, 4.0, start + Duration::from_secs(2));
    tracker.observe(Some(7), true, 4.0, start + Duration::from_secs(3));
    for i in 1..5 {
        assert_eq!(tracker.observe(Some(7), true, 4.0, start + Duration::from_millis(3000 + i * 200)), None);
    }
    assert_eq!(tracker.observe(Some(7), true, 4.0, start + Duration::from_secs(4)), Some(7));
    assert_eq!(tracker.observe(Some(7), true, 4.0, start + Duration::from_millis(4200)), None);
    assert_eq!(tracker.observe(Some(8), true, 4.0, start + Duration::from_secs(5)), None);
}
