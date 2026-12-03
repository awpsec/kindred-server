//! Ends a call after the caller says goodbye and the bot's reply has played.
//!
//! Only the caller's own closing words arm a hang-up. The bot's goodbye is
//! measured from the audio actually relayed (24 kHz, 16-bit mono), because the
//! client buffers playback ahead of real time; the call closes once that audio
//! would have finished playing, never in the middle of it.
use std::time::{Duration, Instant};

const BYTES_PER_SECOND: f64 = 48_000.0;
/// Input transcript older than this no longer belongs to the current utterance.
const UTTERANCE_GAP: Duration = Duration::from_millis(2500);
/// Without any spoken reply, a confirmed goodbye still ends the call.
const SILENT_REPLY_LIMIT: Duration = Duration::from_secs(6);
/// Audio deltas stop arriving well before playback ends; this marks the reply done.
const REPLY_SETTLED: Duration = Duration::from_millis(700);
const TAIL: Duration = Duration::from_millis(450);

#[derive(Default)]
pub(super) struct Farewell {
    utterance: String,
    last_input: Option<Instant>,
    armed: Option<Instant>,
    reply_started: Option<Instant>,
    reply_bytes: usize,
    last_reply_audio: Option<Instant>,
}

fn normalized(text: &str) -> String {
    let lower = text.to_lowercase().replace(['’', '‘'], "'");
    let words: Vec<String> = lower
        .split(|c: char| !(c.is_alphanumeric() || c == '\''))
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect();
    words.join(" ")
}

/// True when an utterance is a closing remark rather than a request.
pub(super) fn is_goodbye(text: &str) -> bool {
    let text = normalized(text);
    if text.is_empty() {
        return false;
    }
    let words = text.split(' ').count();
    // Explicit instructions to end the call, anywhere in a short utterance.
    const EXPLICIT: [&str; 6] = ["hang up", "end the call", "end call", "end this call", "you can hang up", "stop the call"];
    if words <= 12 && EXPLICIT.iter().any(|p| text == *p || text.ends_with(&format!(" {p}")) || text.starts_with(&format!("{p} ")) || text.contains(&format!(" {p} "))) {
        return true;
    }
    // Conversational closings must end the utterance, and the utterance must be short.
    const CLOSINGS: [&str; 15] = [
        "bye", "goodbye", "good bye", "bye bye", "bye now", "see you", "see ya", "see you later",
        "talk to you later", "talk later", "catch you later", "that's all", "that's it",
        "that's all for now", "good night",
    ];
    if words > 10 {
        return false;
    }
    let stripped = text
        .trim_end_matches(" thanks")
        .trim_end_matches(" thank you")
        .trim_end_matches(" for now");
    CLOSINGS.iter().any(|c| stripped == *c || stripped.ends_with(&format!(" {c}")))
}

impl Farewell {
    pub(super) fn input(&mut self, delta: &str, now: Instant) {
        if delta.trim().is_empty() {
            return;
        }
        if self.last_input.is_some_and(|t| now.duration_since(t) > UTTERANCE_GAP) {
            self.utterance.clear();
        }
        self.last_input = Some(now);
        self.utterance.push_str(delta);
        if self.utterance.len() > 600 {
            let mut start = self.utterance.len() - 600;
            while !self.utterance.is_char_boundary(start) {
                start += 1;
            }
            self.utterance.drain(..start);
        }
        if is_goodbye(&self.utterance) {
            if self.armed.is_none() {
                self.armed = Some(now);
                self.reply_started = None;
                self.reply_bytes = 0;
                self.last_reply_audio = None;
            }
        } else {
            // The caller kept talking: this was not the end of the call.
            self.armed = None;
        }
    }
    pub(super) fn output_audio(&mut self, bytes: usize, now: Instant) {
        if self.armed.is_none() {
            return;
        }
        self.reply_started.get_or_insert(now);
        self.reply_bytes += bytes;
        self.last_reply_audio = Some(now);
    }
    pub(super) fn armed(&self) -> bool {
        self.armed.is_some()
    }
    /// Returns true when the call should close now.
    pub(super) fn due(&self, now: Instant) -> bool {
        let Some(armed) = self.armed else { return false };
        match (self.reply_started, self.last_reply_audio) {
            (Some(start), Some(last)) => {
                if now.duration_since(last) < REPLY_SETTLED {
                    return false;
                }
                let playback = Duration::from_secs_f64((self.reply_bytes as f64 / BYTES_PER_SECOND).min(30.0));
                now >= start + playback + TAIL
            }
            _ => now.duration_since(armed) >= SILENT_REPLY_LIMIT,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recognizes_closings_but_not_requests() {
        for text in ["Bye!", "Okay, goodbye.", "Alright, bye.", "Thanks, bye bye", "That's all, thanks", "Cool, talk to you later.", "Okay that's it for now", "You can hang up now", "Hang up", "Bye for now", "Good night!"] {
            assert!(is_goodbye(text), "{text}");
        }
        for text in ["Say bye to Sam for me in the email", "What did we decide later in the meeting", "Later", "Remind me later", "Can you end the call notes summary and then explain the rest of the plan to me in detail", "Goodbye is a song I like, can you find it", ""] {
            assert!(!is_goodbye(text), "{text}");
        }
    }
    #[test]
    fn waits_for_the_spoken_goodbye_to_finish_playing() {
        let t0 = Instant::now();
        let mut f = Farewell::default();
        f.input("All right, ", t0);
        assert!(!f.armed());
        f.input("bye.", t0 + Duration::from_millis(200));
        assert!(f.armed());
        // 1.5 seconds of audio relayed within 300 ms.
        f.output_audio(48_000, t0 + Duration::from_millis(500));
        f.output_audio(24_000, t0 + Duration::from_millis(800));
        assert!(!f.due(t0 + Duration::from_millis(1200)));
        assert!(!f.due(t0 + Duration::from_millis(2000)));
        assert!(f.due(t0 + Duration::from_millis(500 + 1500 + 460)));
    }
    #[test]
    fn continued_speech_disarms_and_silence_still_closes() {
        let t0 = Instant::now();
        let mut f = Farewell::default();
        f.input("okay bye", t0);
        f.input(" actually wait, one more thing", t0 + Duration::from_millis(400));
        assert!(!f.armed());
        let mut g = Farewell::default();
        g.input("goodbye", t0);
        assert!(!g.due(t0 + Duration::from_secs(5)));
        assert!(g.due(t0 + Duration::from_secs(6)));
        // A new utterance after a pause starts fresh.
        let mut h = Farewell::default();
        h.input("find the report", t0);
        h.input("bye", t0 + Duration::from_secs(4));
        assert!(h.armed());
    }
}
