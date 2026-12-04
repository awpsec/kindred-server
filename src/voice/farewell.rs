//! Ends a call after the caller says goodbye and the bot's reply has played.
//!
//! A conversational goodbye needs both sides: the caller's utterance must end
//! with a closing ("okay, bye"), and the assistant's spoken reply must say
//! goodbye back. A misheard word ("one by one"), a confirmation ("yeah, that's
//! it") or a goodbye the assistant answers with a question ("before you go, send
//! the draft?") keeps the call open. Only an explicit instruction ("hang up",
//! "end the call") closes without the assistant's farewell.
//! The bot's reply is measured from the audio actually relayed (24 kHz, 16-bit
//! mono), because the client buffers playback ahead of real time; the call
//! closes once that audio would have finished playing, never in the middle of it.
use std::time::{Duration, Instant};

const BYTES_PER_SECOND: f64 = 48_000.0;
/// Input transcript older than this no longer belongs to the current utterance.
const UTTERANCE_GAP: Duration = Duration::from_millis(2500);
/// Without any spoken reply, an explicit hang-up instruction still ends the call.
const SILENT_REPLY_LIMIT: Duration = Duration::from_secs(6);
/// Audio deltas stop arriving well before playback ends; this marks the reply done.
const REPLY_SETTLED: Duration = Duration::from_millis(700);
const TAIL: Duration = Duration::from_millis(450);

#[derive(Default)]
pub(super) struct Farewell {
    utterance: String,
    last_input: Option<Instant>,
    armed: Option<Instant>,
    explicit: bool,
    reply_text: String,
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

#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Closing {
    /// "Hang up", "end the call": closes even if the assistant says nothing.
    Explicit,
    /// "Okay, bye": closes only once the assistant says goodbye back.
    Conversational,
}

fn ends_with_phrase(text: &str, phrase: &str) -> bool {
    text == phrase || text.ends_with(&format!(" {phrase}"))
}

fn contains_phrase(text: &str, phrase: &str) -> bool {
    text == phrase || text.starts_with(&format!("{phrase} ")) || ends_with_phrase(text, phrase) || text.contains(&format!(" {phrase} "))
}

/// Classifies a caller utterance that closes the call; `None` for anything else.
pub(super) fn closing(text: &str) -> Option<Closing> {
    let text = normalized(text);
    if text.is_empty() {
        return None;
    }
    let words = text.split(' ').count();
    const EXPLICIT: [&str; 6] = ["hang up", "end the call", "end call", "end this call", "you can hang up", "stop the call"];
    if words <= 12 && EXPLICIT.iter().any(|p| contains_phrase(&text, p)) {
        return Some(Closing::Explicit);
    }
    if words > 10 {
        return None;
    }
    // Closings must end a short utterance. Whole words only: "by", "buy" and
    // "one by one" never match "bye". Bare "that's it" / "that's all" are
    // confirmations, so they only count with "for now".
    const CLOSINGS: [&str; 15] = [
        "bye", "goodbye", "good bye", "bye bye", "bye now", "see you", "see ya", "see you later",
        "talk to you later", "talk later", "catch you later", "that's all for now", "that's it for now",
        "good night", "bye for now",
    ];
    let mut stripped = text.as_str();
    for tail in [" thanks", " thank you", " then"] {
        stripped = stripped.strip_suffix(tail).unwrap_or(stripped);
    }
    CLOSINGS.iter().any(|c| ends_with_phrase(stripped, c)).then_some(Closing::Conversational)
}

/// True when an utterance is a closing remark rather than a request.
#[cfg(test)]
pub(super) fn is_goodbye(text: &str) -> bool {
    closing(text).is_some()
}

/// True when the assistant's reply says goodbye back.
fn says_goodbye(text: &str) -> bool {
    let text = normalized(text);
    const FAREWELLS: [&str; 12] = [
        "bye", "goodbye", "good bye", "bye bye", "talk soon", "take care", "see you", "see ya",
        "talk to you later", "catch you later", "good night", "have a good",
    ];
    FAREWELLS.iter().any(|p| contains_phrase(&text, p))
}

impl Farewell {
    pub(super) fn input(&mut self, delta: &str, now: Instant) {
        if delta.trim().is_empty() {
            return;
        }
        if self.last_input.is_some_and(|t| now.duration_since(t) > UTTERANCE_GAP) {
            self.utterance.clear();
            // A new utterance gets a fresh reply to judge.
            self.armed = None;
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
        if let Some(kind) = closing(&self.utterance) {
            self.explicit = kind == Closing::Explicit;
            if self.armed.is_none() {
                self.armed = Some(now);
                self.reply_text.clear();
                self.reply_started = None;
                self.reply_bytes = 0;
                self.last_reply_audio = None;
            }
        } else {
            // The caller kept talking: this was not the end of the call.
            self.armed = None;
        }
    }
    pub(super) fn output_text(&mut self, delta: &str) {
        if self.armed.is_some() && self.reply_text.len() < 2000 {
            self.reply_text.push_str(delta);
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
        if !self.explicit && !says_goodbye(&self.reply_text) {
            // The assistant answered with something other than goodbye
            // (a question, a confirmation), so the conversation continues.
            return false;
        }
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
        for text in ["Bye!", "Okay, goodbye.", "Alright, bye.", "Thanks, bye bye", "That's all for now, thanks", "Cool, talk to you later.", "Okay that's it for now", "You can hang up now", "Hang up", "Bye for now", "Good night!", "Bye then"] {
            assert!(is_goodbye(text), "{text}");
        }
        for text in [
            "Say bye to Sam for me in the email", "What did we decide later in the meeting", "Later", "Remind me later",
            "Can you end the call notes summary and then explain the rest of the plan to me in detail", "Goodbye is a song I like, can you find it", "",
            "Go through them one by one", "one by one", "Stand by", "Buy", "Close by", "Yeah, that's it", "That's all", "That's it",
            "Goodbye email to the team, draft it",
        ] {
            assert!(!is_goodbye(text), "{text}");
        }
        assert_eq!(closing("Okay, bye"), Some(Closing::Conversational));
        assert_eq!(closing("Please hang up"), Some(Closing::Explicit));
    }
    fn say(f: &mut Farewell, words: &str, bytes: usize, at: Instant) {
        f.output_text(words);
        f.output_audio(bytes, at);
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
        say(&mut f, "Bye, talk soon!", 48_000, t0 + Duration::from_millis(500));
        f.output_audio(24_000, t0 + Duration::from_millis(800));
        assert!(!f.due(t0 + Duration::from_millis(1200)));
        assert!(!f.due(t0 + Duration::from_millis(2000)));
        assert!(f.due(t0 + Duration::from_millis(500 + 1500 + 460)));
    }
    #[test]
    fn stays_on_when_the_assistant_does_not_say_goodbye() {
        let t0 = Instant::now();
        let mut f = Farewell::default();
        f.input("okay bye", t0);
        assert!(f.armed());
        say(&mut f, "Before you go, the draft to Dana is still unsent. Want me to send it?", 96_000, t0 + Duration::from_millis(400));
        assert!(!f.due(t0 + Duration::from_secs(10)));
        assert!(!f.due(t0 + Duration::from_secs(60)));
        // No reply at all to a conversational goodbye also keeps the call.
        let mut g = Farewell::default();
        g.input("goodbye", t0);
        assert!(!g.due(t0 + Duration::from_secs(30)));
    }
    #[test]
    fn explicit_hang_up_closes_even_without_a_reply() {
        let t0 = Instant::now();
        let mut f = Farewell::default();
        f.input("you can hang up now", t0);
        assert!(!f.due(t0 + Duration::from_secs(5)));
        assert!(f.due(t0 + Duration::from_secs(6)));
    }
    #[test]
    fn continued_speech_disarms_and_new_utterances_start_fresh() {
        let t0 = Instant::now();
        let mut f = Farewell::default();
        f.input("okay bye", t0);
        f.input(" actually wait, one more thing", t0 + Duration::from_millis(400));
        assert!(!f.armed());
        // Streaming partial "Say bye" is disarmed by the rest of the sentence.
        let mut p = Farewell::default();
        p.input("Say bye", t0);
        p.input(" to Sam for me", t0 + Duration::from_millis(300));
        assert!(!p.armed());
        let mut h = Farewell::default();
        h.input("find the report", t0);
        h.input("bye", t0 + Duration::from_secs(4));
        assert!(h.armed());
        // The assistant asked a question; a later "bye" is judged on its own reply.
        let mut k = Farewell::default();
        k.input("bye", t0);
        say(&mut k, "Want me to send the draft first?", 48_000, t0 + Duration::from_millis(300));
        k.input("no, bye", t0 + Duration::from_secs(5));
        assert!(k.armed());
        assert!(!k.due(t0 + Duration::from_secs(9)));
        say(&mut k, "Okay, bye!", 24_000, t0 + Duration::from_millis(5300));
        assert!(k.due(t0 + Duration::from_secs(7)));
    }
}
