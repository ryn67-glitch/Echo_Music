use std::path::Path;

pub fn waveform(path: &Path) -> Vec<f32> {
    use rodio::{Decoder, Source};
    let Some(file) = std::fs::File::open(path).ok() else { return Vec::new() };
    let Some(decoder) = Decoder::try_from(file).ok() else { return Vec::new() };
    let seconds = decoder.total_duration().unwrap_or_default().as_secs_f64();
    let samples = seconds * f64::from(decoder.sample_rate()) * f64::from(decoder.channels());
    if samples <= 0.0 { return Vec::new(); }
    let mut peaks = vec![0.0_f32; 96];
    for (index, sample) in decoder.enumerate().step_by(256) {
        let bucket = ((index as f64 / samples) * peaks.len() as f64) as usize;
        if bucket < peaks.len() { peaks[bucket] = peaks[bucket].max(sample.abs()); }
    }
    let max = peaks.iter().copied().fold(0.0_f32, f32::max);
    if max > 0.0 { for peak in &mut peaks { *peak = (*peak / max).sqrt(); } }
    peaks
}

fn timestamp(value: &str) -> Option<f32> {
    let (minutes, seconds) = value.split_once(':')?;
    let minutes: u32 = minutes.parse().ok()?;
    let seconds: f32 = seconds.parse().ok()?;
    (seconds.is_finite() && (0.0..60.0).contains(&seconds))
        .then_some(minutes as f32 * 60.0 + seconds)
}

pub fn parse_lyrics(text: &str) -> Vec<(f32, String)> {
    let mut lines = Vec::new();
    for line in text.lines() {
        let mut rest = line.trim();
        let mut times = Vec::new();
        while let Some(after) = rest.strip_prefix('[') {
            let Some((stamp, tail)) = after.split_once(']') else { break };
            let Some(time) = timestamp(stamp) else { break };
            times.push(time);
            rest = tail;
        }
        if !times.is_empty() {
            for time in times { lines.push((time, rest.trim().to_owned())); }
        } else if !line.trim().is_empty() && !line.trim().starts_with('[') {
            lines.push((-1.0, line.trim().to_owned()));
        }
    }
    lines.sort_by(|a, b| a.0.total_cmp(&b.0));
    lines
}

pub fn lyrics(path: &Path) -> Vec<(f32, String)> {
    if let Ok(text) = std::fs::read_to_string(path.with_extension("lrc")) {
        return parse_lyrics(&text);
    }
    use symphonia::core::formats::FormatOptions;
    use symphonia::core::io::MediaSourceStream;
    use symphonia::core::meta::{MetadataOptions, StandardTagKey};
    use symphonia::core::probe::Hint;
    let read = || -> Option<String> {
        let file = std::fs::File::open(path).ok()?;
        let stream = MediaSourceStream::new(Box::new(file), Default::default());
        let mut hint = Hint::new();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) { hint.with_extension(ext); }
        let mut probe = symphonia::default::get_probe()
            .format(&hint, stream, &FormatOptions::default(), &MetadataOptions::default()).ok()?;
        let find = |revision: &symphonia::core::meta::MetadataRevision| {
            revision.tags().iter().find(|tag| tag.std_key == Some(StandardTagKey::Lyrics))
                .map(|tag| tag.value.to_string())
        };
        let result = probe.format.metadata().skip_to_latest().and_then(find)
            .or_else(|| probe.metadata.get().and_then(|mut m| m.skip_to_latest().and_then(find)));
        result
    };
    read().map(|text| parse_lyrics(&text)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn timed_lines_are_sorted_and_repeated() {
        assert_eq!(parse_lyrics("[00:12.50][00:20.00]Hi\n[00:02.00]First"),
            vec![(2.0, "First".into()), (12.5, "Hi".into()), (20.0, "Hi".into())]);
    }
}
