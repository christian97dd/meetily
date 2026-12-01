//! The transcript of the recording in progress, read in batches as it is transcribed: what was said
//! after a cursor, handed over once the conversation pauses. Feeds the local API's follow endpoint and
//! the in-app assistant.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::audio::recording_saver::TranscriptSegment;

/// A batch is ready once nothing new was transcribed for this long (a pause in the conversation)...
const QUIET_FOR: Duration = Duration::from_secs(3);
/// ...or after this long of continuous speech.
const MAX_BATCH_WAIT: Duration = Duration::from_secs(20);
pub const POLL_INTERVAL: Duration = Duration::from_millis(500);

/// A segment made only of these words is greeting or small talk, not worth reading.
const SMALL_TALK_WORDS: &[&str] = &[
    "hola", "como", "estas", "estan", "andas", "andan", "va", "todo", "bien", "que", "tal", "y", "vos", "tu",
    "buen", "buenos", "buena", "buenas", "dia", "dias", "tardes", "noches", "chau", "adios", "nos", "vemos",
    "gracias", "muchas", "si", "no", "ok", "okay", "dale", "listo", "perfecto", "joya", "bueno", "genial",
    "me", "se", "escuchan", "escuchas", "escucha", "oyen", "hi", "hello", "hey", "thanks", "thank", "you",
    "bye", "yes", "yeah", "good", "morning", "how", "are", "fine", "great", "can", "hear", "eh", "mmm",
    "ah", "aja",
];

/// One line of the live transcript, ready to read.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LiveLine {
    /// "[mm:ss]" from the start of the recording.
    pub time: String,
    /// "You", "Others" or "Speaker N".
    pub speaker: Option<String>,
    pub text: String,
}

impl LiveLine {
    pub fn render(&self) -> String {
        match &self.speaker {
            Some(speaker) => format!("{} {}: {}", self.time, speaker, self.text),
            None => format!("{} {}", self.time, self.text),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Batch {
    pub lines: Vec<LiveLine>,
    /// Cursor to pass next time: segments read so far in this recording.
    pub next: usize,
    pub recording: bool,
}

fn normalize_word(word: &str) -> String {
    word.chars()
        .filter(|c| c.is_alphanumeric())
        .map(|c| match c {
            'á' | 'Á' => 'a',
            'é' | 'É' => 'e',
            'í' | 'Í' => 'i',
            'ó' | 'Ó' => 'o',
            'ú' | 'Ú' | 'ü' | 'Ü' => 'u',
            other => other.to_ascii_lowercase(),
        })
        .collect()
}

/// Greetings, small talk and transcription artifacts like "[BLANK_AUDIO]" or "(music)".
pub fn is_small_talk(text: &str) -> bool {
    let text = text.trim();
    if text.is_empty() || (text.starts_with('[') && text.ends_with(']')) || (text.starts_with('(') && text.ends_with(')')) {
        return true;
    }
    text.split_whitespace()
        .map(normalize_word)
        .filter(|word| !word.is_empty())
        .all(|word| SMALL_TALK_WORDS.contains(&word.as_str()))
}

/// Whether what accumulated after the cursor should be handed over now.
pub fn batch_ready(new_segments: usize, since_first_new: Duration, since_last_new: Duration, recording: bool) -> bool {
    new_segments > 0 && (!recording || since_last_new >= QUIET_FOR || since_first_new >= MAX_BATCH_WAIT)
}

/// The lines worth reading among `segments`, in the order they were spoken.
pub fn lines(segments: &[TranscriptSegment]) -> Vec<LiveLine> {
    let mut spoken: Vec<&TranscriptSegment> = segments.iter().filter(|s| !is_small_talk(&s.text)).collect();
    // Parallel transcription workers can finish slightly out of order
    spoken.sort_by(|a, b| a.audio_start_time.total_cmp(&b.audio_start_time));
    let no_names = HashMap::new();
    spoken
        .into_iter()
        .map(|s| {
            let total = s.audio_start_time.max(0.0) as u64;
            LiveLine {
                time: format!("[{:02}:{:02}]", total / 60, total % 60),
                speaker: crate::local_api::speaker_label(s.speaker.as_deref(), &no_names),
                text: s.text.trim().to_string(),
            }
        })
        .collect()
}

/// Segments transcribed so far in the recording in progress (empty when not recording).
pub async fn snapshot() -> (Vec<TranscriptSegment>, bool) {
    let recording = crate::audio::recording_commands::is_recording().await;
    let segments = crate::audio::recording_commands::get_transcript_history().await.unwrap_or_default();
    (segments, recording)
}

/// Tracks when segments started and last arrived after a cursor.
#[derive(Debug, Default)]
pub struct Arrivals {
    count: usize,
    first_at: Option<Instant>,
    last_at: Option<Instant>,
}

impl Arrivals {
    pub fn observe(&mut self, new_segments: usize, now: Instant) {
        if new_segments == 0 {
            *self = Self::default();
        } else if new_segments != self.count {
            self.count = new_segments;
            self.first_at.get_or_insert(now);
            self.last_at = Some(now);
        }
    }

    pub fn ready(&self, recording: bool, now: Instant) -> bool {
        let since = |at: Option<Instant>| at.map_or(Duration::ZERO, |t| now - t);
        batch_ready(self.count, since(self.first_at), since(self.last_at), recording)
    }
}

/// Waits for the next batch after `after` (segments already read), for up to `max_wait`. Returns early
/// when the recording ends; may return no lines.
pub async fn wait_for_batch(after: usize, max_wait: Duration) -> Batch {
    let started = Instant::now();
    let mut arrivals = Arrivals::default();
    loop {
        let (segments, recording) = snapshot().await;
        // A cursor past the end belongs to a previous recording
        let after = if after > segments.len() { 0 } else { after };
        let now = Instant::now();
        arrivals.observe(segments.len() - after, now);
        if !recording || arrivals.ready(recording, now) || now - started >= max_wait {
            return Batch { lines: lines(&segments[after..]), next: segments.len(), recording };
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn segment(start: f64, speaker: &str, text: &str) -> TranscriptSegment {
        TranscriptSegment {
            id: String::new(),
            text: text.to_string(),
            audio_start_time: start,
            audio_end_time: start + 2.0,
            duration: 2.0,
            display_time: String::new(),
            confidence: 0.9,
            sequence_id: 0,
            speaker: Some(speaker.to_string()),
        }
    }

    #[test]
    fn greetings_and_artifacts_are_small_talk() {
        assert!(is_small_talk("Hola, ¿cómo estás?"));
        assert!(is_small_talk("¿Me escuchan?"));
        assert!(is_small_talk("Buen día, ¿todo bien?"));
        assert!(is_small_talk("[BLANK_AUDIO]"));
        assert!(is_small_talk("  "));
        assert!(is_small_talk("Hi, how are you?"));
    }

    #[test]
    fn anything_with_content_is_not_small_talk() {
        assert!(!is_small_talk("¿Cómo está el clima hoy?"));
        assert!(!is_small_talk("Hola, ¿cómo vamos con el deploy?"));
        assert!(!is_small_talk("¿Cuánto es el dólar?"));
    }

    #[test]
    fn a_batch_waits_for_a_pause_unless_speech_goes_on_too_long() {
        let s = Duration::from_secs;
        assert!(!batch_ready(0, s(60), s(60), true));
        assert!(!batch_ready(2, s(2), s(1), true));
        assert!(batch_ready(2, s(5), s(3), true));
        assert!(batch_ready(9, s(20), s(0), true));
    }

    #[test]
    fn whatever_is_left_is_handed_over_when_the_recording_ends() {
        assert!(batch_ready(1, Duration::ZERO, Duration::ZERO, false));
    }

    #[test]
    fn arrivals_restart_the_quiet_wait_on_every_new_segment() {
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let mut arrivals = Arrivals::default();
        arrivals.observe(1, at(0));
        arrivals.observe(2, at(2));
        assert!(!arrivals.ready(true, at(4)));
        assert!(arrivals.ready(true, at(5)));
        arrivals.observe(0, at(6));
        assert!(!arrivals.ready(true, at(30)));
    }

    #[test]
    fn lines_are_labelled_ordered_and_skip_small_talk() {
        let segments = [
            segment(65.0, "system", "¿Cómo está el clima hoy?"),
            segment(61.0, "mic", "Hola, ¿cómo están?"),
            segment(62.5, "mic", "Arrancamos con la demo"),
        ];
        let rendered: Vec<String> = lines(&segments).iter().map(LiveLine::render).collect();
        assert_eq!(rendered, ["[01:02] You: Arrancamos con la demo", "[01:05] Others: ¿Cómo está el clima hoy?"]);
    }
}
