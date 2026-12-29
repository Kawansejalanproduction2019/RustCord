//! MeetingTranscript: a local, per-speaker transcript of a voice meeting,
//! with machine-marked decisions and tasks, keyword alerts, and one-click
//! delete. Everything stays on this PC.
//!
//! Attribution is certain by construction: text arrives on a participant's
//! own stream (their decoded voice frames, or their per-participant
//! recording file), so the speaker is the stream's owner, never a guess
//! from mixed audio. The filter decides whose streams are noted at all;
//! a filtered-out participant's text is dropped before it is stored.
//!
//! Speech-to-text gate (measured, see docs/fork11-record-transcript.md):
//! no Indonesian model is both small enough to bundle and accurate enough
//! to trust. Whisper tiny (75 MiB ggml) scores 51.7 % WER on Indonesian
//! FLEURS and base (142 MiB) 33.1 % — both useless for meeting notes.
//! Small (466 MiB, ~852 MB RAM) reaches 16.3 % on clean read speech and
//! ~31 % on mixed spontaneous Indonesian, and live transcription would
//! need one stream per participant on top of the call and the game.
//! Vosk has no official Indonesian model. So this plugin bundles NO
//! engine and never pretends otherwise: [`NoEngine`] is the default and
//! says so in the panel. The engine is installed in-app only after the
//! user's explicit consent (a ~199 MB download, stated before it starts),
//! or the user points the settings at a whisper.cpp binary and model they
//! already have ([`ExternalWhisperCpp`], runs entirely on this PC).
//! Nothing downloads without that consent; without an engine, importing
//! reports that none is available instead of faking text.
//!
//! Recording itself lives in the voice crate (`record.rs`); this module
//! owns the notes. Both start only from an explicit panel click.

use crate::{Category, Plugin, PluginMeta, PluginSettings, SettingDef};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const ID: &str = "MeetingTranscript";

// ---------------------------------------------------------------------------
// The STT gate, as data, so the panel and docs quote the same numbers.
// ---------------------------------------------------------------------------

/// One candidate local model, judged for Indonesian meeting speech.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ModelGate {
    pub model: &'static str,
    pub disk_mb: u32,
    pub ram_mb: u32,
    /// Indonesian WER on FLEURS (clean read speech), Whisper paper table 13.
    pub wer_id_fleurs: f32,
    pub verdict: &'static str,
}

pub const STT_GATE: &[ModelGate] = &[
    ModelGate { model: "whisper tiny (ggml)", disk_mb: 75, ram_mb: 273, wer_id_fleurs: 51.7, verdict: "ditolak: separuh kata salah" },
    ModelGate { model: "whisper base (ggml)", disk_mb: 142, ram_mb: 388, wer_id_fleurs: 33.1, verdict: "ditolak: sepertiga kata salah" },
    ModelGate { model: "whisper small (ggml)", disk_mb: 466, ram_mb: 852, wer_id_fleurs: 16.3, verdict: "tidak dibundel: 466 MB + ~31% WER di bicara spontan; layak hanya sebagai engine eksternal pilihan user" },
    ModelGate { model: "vosk small", disk_mb: 50, ram_mb: 300, wer_id_fleurs: f32::NAN, verdict: "ditolak: tidak ada model Bahasa Indonesia resmi" },
];

/// The one-line truth the panel shows when no engine is configured.
pub const NO_ENGINE_MESSAGE: &str =
    "Belum ada engine transkrip lokal. Pasang engine di dalam aplikasi dengan persetujuan eksplisit (unduhan sekitar 199 MB), atau arahkan pengaturan ke whisper.cpp + model yang sudah ada di PC ini. Tanpa engine rekaman tetap jalan dan tidak ada teks yang dikarang.";

// ---------------------------------------------------------------------------
// Participants, filter, segments
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Participant {
    pub user_id: u64,
    pub name: String,
}

/// Whose streams get noted. `Only` with an empty set notes nobody — the
/// panel's checkboxes mean exactly what they show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParticipantFilter {
    All,
    Only(HashSet<u64>),
}

impl ParticipantFilter {
    pub fn allows(&self, user_id: u64) -> bool {
        match self {
            ParticipantFilter::All => true,
            ParticipantFilter::Only(set) => set.contains(&user_id),
        }
    }
}

/// A machine mark on a segment. Always labelled as machine-made in the
/// summary: cues are heuristics, a human checks them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mark {
    Decision,
    Task { assignee: Option<String> },
    Question,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Segment {
    pub user_id: u64,
    pub name: String,
    pub start: Duration,
    pub end: Duration,
    pub text: String,
    pub marks: Vec<Mark>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeywordAlert {
    pub keyword: String,
    pub user_id: u64,
    pub name: String,
    pub at: Duration,
    pub text: String,
}

/// What one ingested piece of text produced.
#[derive(Clone, Debug, PartialEq)]
pub struct Ingested {
    pub segment: Segment,
    pub alerts: Vec<KeywordAlert>,
}

#[derive(Clone, Debug)]
pub struct TranscriptConfig {
    pub filter: ParticipantFilter,
    /// Extra alert words, on top of the user's own name.
    pub keywords: Vec<String>,
    /// The local user's display name; mentioning it alerts by default.
    pub own_name: String,
    pub alert_on_own_name: bool,
}

impl Default for TranscriptConfig {
    fn default() -> Self {
        Self {
            filter: ParticipantFilter::All,
            keywords: Vec::new(),
            own_name: String::new(),
            alert_on_own_name: true,
        }
    }
}

impl TranscriptConfig {
    pub fn from_settings(settings: &PluginSettings, own_name: String) -> Self {
        let keywords = settings
            .text("keywords")
            .split(',')
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
            .collect();
        Self {
            filter: ParticipantFilter::All,
            keywords,
            own_name,
            alert_on_own_name: settings.bool("alertOwnName"),
        }
    }

    fn alert_words(&self) -> Vec<String> {
        let mut words: Vec<String> = self
            .keywords
            .iter()
            .map(|k| k.to_lowercase())
            .filter(|k| !k.is_empty())
            .collect();
        if self.alert_on_own_name && !self.own_name.trim().is_empty() {
            words.push(self.own_name.trim().to_lowercase());
        }
        words.sort();
        words.dedup();
        words
    }
}

/// Decision/task cues in Indonesian and English meeting speech. Deliberately
/// narrow: a missed mark is recoverable in the full transcript, a false
/// "keputusan" in the summary is not.
const DECISION_CUES: &[&str] = &[
    "keputusan",
    "diputuskan",
    "disepakati",
    "sepakat",
    "kita putuskan",
    "jadi kita pakai",
    "fix kita",
    "agreed",
    "decision:",
    "we decided",
];
const TASK_CUES: &[&str] = &[
    "tugas",
    "tolong kerjakan",
    "tolong selesaikan",
    "kerjakan",
    "selesaikan",
    "deadline",
    "follow up",
    "follow-up",
    "action item",
    "jangan lupa",
    "nanti kamu",
    "assign",
];

/// Question phrases that count anywhere in the utterance (word-ish).
const QUESTION_PHRASES: &[&str] = &[
    "tolong jawab",
    "mohon dijawab",
    "bisa jelaskan",
    "tolong jelaskan",
    "ada yang tahu",
    "pertanyaannya",
    "question:",
    "can someone explain",
    "anyone know",
];
/// Bare question words count only as the first word: STT punctuation is
/// unreliable, but "kapan-kapan kita bahas" or "siapa saja boleh ikut"
/// mid-sentence must not become a question in the summary.
const QUESTION_STARTERS: &[&str] = &[
    "apakah",
    "kapan",
    "siapa",
    "bagaimana",
    "kenapa",
    "mengapa",
    "dimana",
    "berapa",
    "bisakah",
    "maukah",
    "sudahkah",
    "belumkah",
];

fn is_question(text: &str, lower: &str) -> bool {
    if text.contains('?') {
        return true;
    }
    if QUESTION_PHRASES.iter().any(|cue| keyword_hit(text, cue)) {
        return true;
    }
    let mut words = lower.split_whitespace();
    let first = words
        .next()
        .unwrap_or("")
        .trim_matches(|c: char| !c.is_alphanumeric());
    let second = words
        .next()
        .unwrap_or("")
        .trim_matches(|c: char| !c.is_alphanumeric());
    // A hyphenated first token ("kapan-kapan") is not the bare word, and
    // "siapa saja boleh ikut" is a statement, not a question.
    (QUESTION_STARTERS.contains(&first) && second != "saja")
        || lower.trim_start().starts_with("di mana ")
}

/// Classify one utterance. Returns decision, task and/or question marks.
pub fn classify(text: &str) -> Vec<Mark> {
    let lower = text.to_lowercase();
    let mut marks = Vec::new();
    if DECISION_CUES.iter().any(|cue| lower.contains(cue)) {
        marks.push(Mark::Decision);
    }
    if TASK_CUES.iter().any(|cue| lower.contains(cue)) {
        marks.push(Mark::Task {
            assignee: assignee(text, &lower),
        });
    }
    if is_question(text, &lower) {
        marks.push(Mark::Question);
    }
    marks
}

/// "tugas untuk Riko", "assign ke Riko", "@Riko tolong ..." — the name
/// after the cue, capitalised as spoken. `None` when nobody is named.
fn assignee(text: &str, lower: &str) -> Option<String> {
    for cue in [
        "tugas untuk ",
        "assign ke ",
        "assign to ",
        "ditugaskan ke ",
        "untuk ",
    ] {
        if let Some(at) = lower.find(cue) {
            let rest = &text[at + cue.len()..];
            let name: String = rest
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '-')
                .collect();
            if !name.is_empty()
                && !matches!(
                    name.to_lowercase().as_str(),
                    "besok" | "nanti" | "ini" | "itu" | "kita" | "semua"
                )
            {
                return Some(name);
            }
        }
    }
    if let Some(at) = text.find('@') {
        let name: String = text[at + 1..]
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '-')
            .collect();
        if !name.is_empty() {
            return Some(name);
        }
    }
    None
}

/// Word-ish keyword match: case-insensitive, and the keyword must not be
/// buried inside a longer word ("raka" does not fire on "berakar").
pub fn keyword_hit(text: &str, keyword_lower: &str) -> bool {
    if keyword_lower.is_empty() {
        return false;
    }
    let lower = text.to_lowercase();
    let mut from = 0;
    while let Some(rel) = lower[from..].find(keyword_lower) {
        let at = from + rel;
        let before_ok = lower[..at]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric());
        let after_ok = lower[at + keyword_lower.len()..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_alphanumeric());
        if before_ok && after_ok {
            return true;
        }
        from = at + keyword_lower.len().max(1);
    }
    false
}

/// `[mm:ss]`, hours when needed: `[1:02:03]`.
pub fn timestamp(at: Duration) -> String {
    let secs = at.as_secs();
    if secs >= 3600 {
        format!(
            "[{}:{:02}:{:02}]",
            secs / 3600,
            (secs % 3600) / 60,
            secs % 60
        )
    } else {
        format!("[{:02}:{:02}]", secs / 60, secs % 60)
    }
}

/// The meeting summary: machine-marked decisions and tasks, talk time per
/// speaker. Built from segments only; nothing is invented.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Summary {
    pub decisions: Vec<Segment>,
    pub tasks: Vec<Segment>,
    pub questions: Vec<Segment>,
    /// (name, spoken seconds, segment count), most talkative first.
    pub speakers: Vec<(String, f64, usize)>,
}

impl Summary {
    pub fn is_empty(&self) -> bool {
        self.decisions.is_empty()
            && self.tasks.is_empty()
            && self.questions.is_empty()
            && self.speakers.is_empty()
    }
}

/// One participant's speaking timeline: their segments merged into
/// turns (overlapping or touching intervals become one turn).
#[derive(Clone, Debug, PartialEq)]
pub struct SpeakerTimeline {
    pub user_id: u64,
    pub name: String,
    /// Merged speaking intervals, in time order.
    pub intervals: Vec<(Duration, Duration)>,
    /// Total speaking seconds (own overlaps counted once).
    pub talk_seconds: f64,
    /// Share of all speaking time, 0.0..=1.0 (overlaps count for each
    /// speaker, so shares still sum to 1.0).
    pub talk_share: f64,
    pub longest_turn_seconds: f64,
    /// Merged turns, not raw segments.
    pub turn_count: usize,
    pub segment_count: usize,
    /// Seconds this participant spoke while at least one other
    /// participant was also speaking.
    pub overlap_seconds: f64,
}

/// A stretch with nobody speaking, inside the noted span.
#[derive(Clone, Debug, PartialEq)]
pub struct SilenceGap {
    pub start: Duration,
    pub end: Duration,
    pub seconds: f64,
}

/// The whole-call recap, derived from segments only.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CallRecap {
    /// First segment start / last segment end; `None` when empty.
    pub start: Option<Duration>,
    pub end: Option<Duration>,
    /// Span from first start to last end, silence included.
    pub duration_seconds: f64,
    /// Participant names, most talkative first.
    pub participants: Vec<String>,
    pub participant_count: usize,
    pub segment_count: usize,
    /// Sum of per-participant speaking time (overlap counts per speaker).
    pub total_talk_seconds: f64,
    /// Seconds with two or more participants speaking at once.
    pub overlap_seconds: f64,
    /// Silence gaps strictly longer than 30 s, in time order. Leading
    /// and trailing silence is unknown, so it is never reported.
    pub silence_gaps: Vec<SilenceGap>,
    pub decision_count: usize,
    pub task_count: usize,
    pub question_count: usize,
    /// Most frequent content words (at least twice, stopwords and
    /// speaker names excluded), count descending then word ascending,
    /// so the result is deterministic. At most 8.
    pub top_keywords: Vec<(String, usize)>,
}

/// Merge overlapping or touching intervals; input need not be sorted.
fn merge_intervals(mut intervals: Vec<(Duration, Duration)>) -> Vec<(Duration, Duration)> {
    intervals.retain(|(start, end)| end > start);
    intervals.sort();
    let mut merged: Vec<(Duration, Duration)> = Vec::new();
    for (start, end) in intervals {
        match merged.last_mut() {
            Some((_, last_end)) if start <= *last_end => {
                *last_end = (*last_end).max(end);
            }
            _ => merged.push((start, end)),
        }
    }
    merged
}

/// (global overlap seconds, per-user overlap seconds) via a sweep line.
/// A participant overlapping only themselves is not an overlap.
fn overlap_stats(segments: &[Segment]) -> (f64, HashMap<u64, f64>) {
    let mut events: Vec<(f64, u64, i32)> = Vec::new();
    for s in segments {
        if s.end > s.start {
            events.push((s.start.as_secs_f64(), s.user_id, 1));
            events.push((s.end.as_secs_f64(), s.user_id, -1));
        }
    }
    events.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut active: HashMap<u64, i32> = HashMap::new();
    let mut per_user: HashMap<u64, f64> = HashMap::new();
    let mut global = 0.0;
    let mut prev: Option<f64> = None;
    let mut i = 0;
    while i < events.len() {
        let at = events[i].0;
        if let Some(from) = prev {
            let span = at - from;
            let speakers: Vec<u64> = active
                .iter()
                .filter(|(_, count)| **count > 0)
                .map(|(user, _)| *user)
                .collect();
            if span > 0.0 && speakers.len() >= 2 {
                global += span;
                for user in speakers {
                    *per_user.entry(user).or_default() += span;
                }
            }
        }
        // Apply every event at this instant before the next span, so
        // touching intervals never count as overlapping.
        while i < events.len() && events[i].0 == at {
            *active.entry(events[i].1).or_default() += events[i].2;
            i += 1;
        }
        prev = Some(at);
    }
    (global, per_user)
}

const STOPWORDS: &[&str] = &[
    "yang", "untuk", "dengan", "dari", "pada", "tidak", "akan", "sudah", "kita", "kami", "kamu",
    "saya", "aku", "dia", "ini", "itu", "juga", "bisa", "ada", "jadi", "kalau", "tapi", "atau",
    "dan", "di", "ke", "ya", "aja", "saja", "nanti", "lagi", "terus", "banget", "kayak", "gitu",
    "the", "and", "for", "with", "that", "this", "you", "are", "have", "will", "just", "like",
];

fn top_keywords(segments: &[Segment]) -> Vec<(String, usize)> {
    let names: HashSet<String> = segments
        .iter()
        .flat_map(|s| {
            s.name
                .to_lowercase()
                .split(|c: char| !c.is_alphanumeric())
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .collect();
    let mut counts: HashMap<String, usize> = HashMap::new();
    for segment in segments {
        for word in segment
            .text
            .to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
        {
            if word.chars().count() >= 4 && !STOPWORDS.contains(&word) && !names.contains(word) {
                *counts.entry(word.to_string()).or_default() += 1;
            }
        }
    }
    let mut words: Vec<(String, usize)> = counts.into_iter().filter(|(_, n)| *n >= 2).collect();
    words.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    words.truncate(8);
    words
}

/// One transcript session. Starts only via [`Session::start_manual`].
#[derive(Default)]
pub struct Session {
    on: bool,
    config: TranscriptConfig,
    segments: Vec<Segment>,
    alerts: Vec<KeywordAlert>,
}

impl Session {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_on(&self) -> bool {
        self.on
    }

    pub fn segments(&self) -> &[Segment] {
        &self.segments
    }

    pub fn alerts(&self) -> &[KeywordAlert] {
        &self.alerts
    }

    /// Turn noting on. The only entry point, named for the explicit panel
    /// click; joining voice never starts a transcript.
    pub fn start_manual(&mut self, config: TranscriptConfig) {
        self.config = config;
        self.on = true;
    }

    pub fn stop(&mut self) {
        self.on = false;
    }

    /// Leaving voice ends noting, like recording. Notes stay until the
    /// user deletes them.
    pub fn on_voice_left(&mut self) {
        self.stop();
    }

    /// Change the filter/keywords mid-meeting; already-noted segments stay.
    pub fn reconfigure(&mut self, config: TranscriptConfig) {
        self.config = config;
    }

    /// Note one utterance from `speaker`'s own stream. Returns `None`
    /// when noting is off, the speaker is filtered out, or the text is
    /// blank — in every case nothing is stored.
    pub fn ingest(
        &mut self,
        speaker: &Participant,
        start: Duration,
        end: Duration,
        text: &str,
    ) -> Option<Ingested> {
        if !self.on || !self.config.filter.allows(speaker.user_id) {
            return None;
        }
        let text = text.trim();
        if text.is_empty() {
            return None;
        }
        let segment = Segment {
            user_id: speaker.user_id,
            name: speaker.name.clone(),
            start,
            end: end.max(start),
            text: text.to_string(),
            marks: classify(text),
        };
        let alerts: Vec<KeywordAlert> = self
            .config
            .alert_words()
            .into_iter()
            .filter(|word| keyword_hit(text, word))
            .map(|keyword| KeywordAlert {
                keyword,
                user_id: speaker.user_id,
                name: speaker.name.clone(),
                at: start,
                text: text.to_string(),
            })
            .collect();
        self.alerts.extend(alerts.iter().cloned());
        self.segments.push(segment.clone());
        // Batch transcription ingests one participant at a time, so
        // arrival order is not time order. Keep the notes sorted.
        self.segments.sort_by(|a, b| {
            a.start
                .cmp(&b.start)
                .then(a.end.cmp(&b.end))
                .then(a.user_id.cmp(&b.user_id))
        });
        self.alerts.sort_by(|a, b| a.at.cmp(&b.at));
        Some(Ingested { segment, alerts })
    }

    pub fn summary(&self) -> Summary {
        let mut summary = Summary::default();
        let mut talk: HashMap<u64, (String, f64, usize)> = HashMap::new();
        for segment in &self.segments {
            if segment.marks.contains(&Mark::Decision) {
                summary.decisions.push(segment.clone());
            }
            if segment.marks.iter().any(|m| matches!(m, Mark::Task { .. })) {
                summary.tasks.push(segment.clone());
            }
            if segment.marks.contains(&Mark::Question) {
                summary.questions.push(segment.clone());
            }
            let entry = talk
                .entry(segment.user_id)
                .or_insert_with(|| (segment.name.clone(), 0.0, 0));
            entry.1 += (segment.end - segment.start).as_secs_f64();
            entry.2 += 1;
        }
        summary.speakers = talk.into_values().collect();
        summary
            .speakers
            .sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        summary
    }

    /// Segments whose text contains `query`, word-ish and
    /// case-insensitive ("deploy" hits, "dep" and "deployment" do not;
    /// a multi-word query matches as a phrase). Blank query, no hits.
    /// Speaker names are not searched; the text is.
    pub fn search(&self, query: &str) -> Vec<Segment> {
        let query = query.trim().to_lowercase();
        if query.is_empty() {
            return Vec::new();
        }
        self.segments
            .iter()
            .filter(|segment| keyword_hit(&segment.text, &query))
            .cloned()
            .collect()
    }

    /// Per-participant speaking timeline, most talkative first.
    pub fn speaker_timeline(&self) -> Vec<SpeakerTimeline> {
        let (_, overlap) = overlap_stats(&self.segments);
        let mut by_user: HashMap<u64, (String, Vec<(Duration, Duration)>, usize)> = HashMap::new();
        for segment in &self.segments {
            let entry = by_user
                .entry(segment.user_id)
                .or_insert_with(|| (segment.name.clone(), Vec::new(), 0));
            entry.1.push((segment.start, segment.end));
            entry.2 += 1;
        }
        let mut timelines: Vec<SpeakerTimeline> = by_user
            .into_iter()
            .map(|(user_id, (name, intervals, segment_count))| {
                let intervals = merge_intervals(intervals);
                let talk_seconds: f64 = intervals
                    .iter()
                    .map(|(start, end)| (*end - *start).as_secs_f64())
                    .sum();
                let longest_turn_seconds = intervals
                    .iter()
                    .map(|(start, end)| (*end - *start).as_secs_f64())
                    .fold(0.0, f64::max);
                SpeakerTimeline {
                    user_id,
                    name,
                    turn_count: intervals.len(),
                    intervals,
                    talk_seconds,
                    talk_share: 0.0,
                    longest_turn_seconds,
                    segment_count,
                    overlap_seconds: overlap.get(&user_id).copied().unwrap_or(0.0),
                }
            })
            .collect();
        let total: f64 = timelines.iter().map(|t| t.talk_seconds).sum();
        if total > 0.0 {
            for timeline in &mut timelines {
                timeline.talk_share = timeline.talk_seconds / total;
            }
        }
        timelines.sort_by(|a, b| {
            b.talk_seconds
                .total_cmp(&a.talk_seconds)
                .then(a.name.cmp(&b.name))
                .then(a.user_id.cmp(&b.user_id))
        });
        timelines
    }

    /// Seconds with two or more participants speaking at once.
    pub fn overlap_seconds(&self) -> f64 {
        overlap_stats(&self.segments).0
    }

    /// The whole-call recap: span, participants, talk, overlap, long
    /// silences, mark counts and top keywords.
    pub fn recap(&self) -> CallRecap {
        let timeline = self.speaker_timeline();
        let start = self.segments.iter().map(|s| s.start).min();
        let end = self.segments.iter().map(|s| s.end).max();
        let union = merge_intervals(self.segments.iter().map(|s| (s.start, s.end)).collect());
        let silence_gaps = union
            .windows(2)
            .filter_map(|pair| {
                let seconds = (pair[1].0 - pair[0].1).as_secs_f64();
                (seconds > 30.0).then_some(SilenceGap {
                    start: pair[0].1,
                    end: pair[1].0,
                    seconds,
                })
            })
            .collect();
        let summary = self.summary();
        CallRecap {
            start,
            end,
            duration_seconds: match (start, end) {
                (Some(start), Some(end)) => (end - start).as_secs_f64(),
                _ => 0.0,
            },
            participants: timeline.iter().map(|t| t.name.clone()).collect(),
            participant_count: timeline.len(),
            segment_count: self.segments.len(),
            total_talk_seconds: timeline.iter().map(|t| t.talk_seconds).sum(),
            overlap_seconds: self.overlap_seconds(),
            silence_gaps,
            decision_count: summary.decisions.len(),
            task_count: summary.tasks.len(),
            question_count: summary.questions.len(),
            top_keywords: top_keywords(&self.segments),
        }
    }

    /// The notes as a local markdown file: recap, summary (labelled
    /// machine-marked), speaker timeline, then the full transcript.
    pub fn render_markdown(&self, title: &str) -> String {
        let summary = self.summary();
        let recap = self.recap();
        let mut out = format!("# Transkrip rapat — {title}\n\nCatatan lokal dari RustCord. Atribusi per pembicara dari stream masing-masing.\n");
        out.push_str("\n## Rekap panggilan\n\n");
        if recap.segment_count == 0 {
            out.push_str("Belum ada ucapan yang tercatat.\n");
        } else {
            out.push_str(&format!(
                "- Durasi tercatat: {:.0} detik ({} sampai {})\n",
                recap.duration_seconds,
                timestamp(recap.start.unwrap_or_default()),
                timestamp(recap.end.unwrap_or_default())
            ));
            out.push_str(&format!(
                "- Peserta ({}): {}\n",
                recap.participant_count,
                recap.participants.join(", ")
            ));
            out.push_str(&format!(
                "- Total bicara: {:.0} detik, tumpang tindih bicara: {:.0} detik\n",
                recap.total_talk_seconds, recap.overlap_seconds
            ));
            out.push_str(&format!(
                "- Keputusan: {}, tugas: {}, pertanyaan: {}\n",
                recap.decision_count, recap.task_count, recap.question_count
            ));
            if recap.silence_gaps.is_empty() {
                out.push_str("- Jeda hening lebih dari 30 detik: tidak ada\n");
            } else {
                out.push_str("- Jeda hening lebih dari 30 detik:\n");
                for gap in &recap.silence_gaps {
                    out.push_str(&format!(
                        "  - {} sampai {} ({:.0} detik)\n",
                        timestamp(gap.start),
                        timestamp(gap.end),
                        gap.seconds
                    ));
                }
            }
            if !recap.top_keywords.is_empty() {
                let words: Vec<String> = recap
                    .top_keywords
                    .iter()
                    .map(|(word, count)| format!("{word} ({count}x)"))
                    .collect();
                out.push_str(&format!("- Kata kunci teratas: {}\n", words.join(", ")));
            }
        }
        out.push_str("\n## Ringkasan (ditandai mesin, periksa lagi)\n");
        if summary.decisions.is_empty() && summary.tasks.is_empty() && summary.questions.is_empty()
        {
            out.push_str("\nTidak ada keputusan/tugas/pertanyaan yang tertandai.\n");
        }
        if !summary.decisions.is_empty() {
            out.push_str("\n### Keputusan\n");
            for s in &summary.decisions {
                out.push_str(&format!(
                    "- {} {}: {}\n",
                    timestamp(s.start),
                    s.name,
                    s.text
                ));
            }
        }
        if !summary.tasks.is_empty() {
            out.push_str("\n### Tugas\n");
            for s in &summary.tasks {
                let assignee = s.marks.iter().find_map(|m| match m {
                    Mark::Task { assignee } => assignee.clone(),
                    _ => None,
                });
                match assignee {
                    Some(name) => out.push_str(&format!(
                        "- [ ] {} {} (untuk {}): {}\n",
                        timestamp(s.start),
                        s.name,
                        name,
                        s.text
                    )),
                    None => out.push_str(&format!(
                        "- [ ] {} {}: {}\n",
                        timestamp(s.start),
                        s.name,
                        s.text
                    )),
                }
            }
        }
        if !summary.questions.is_empty() {
            out.push_str("\n### Pertanyaan\n");
            for s in &summary.questions {
                out.push_str(&format!(
                    "- {} {}: {}\n",
                    timestamp(s.start),
                    s.name,
                    s.text
                ));
            }
        }
        if !summary.speakers.is_empty() {
            out.push_str("\n### Pembicara\n");
            for (name, secs, count) in &summary.speakers {
                out.push_str(&format!("- {name}: {secs:.0} detik, {count} ucapan\n"));
            }
        }
        let timeline = self.speaker_timeline();
        if !timeline.is_empty() {
            out.push_str("\n### Linimasa pembicara\n");
            for t in &timeline {
                out.push_str(&format!(
                    "- {}: {:.0} detik ({:.1}% waktu bicara), {} giliran, terpanjang {:.0} detik, tumpang tindih {:.0} detik\n",
                    t.name,
                    t.talk_seconds,
                    t.talk_share * 100.0,
                    t.turn_count,
                    t.longest_turn_seconds,
                    t.overlap_seconds
                ));
                for (start, end) in &t.intervals {
                    out.push_str(&format!("  - {}-{}\n", timestamp(*start), timestamp(*end)));
                }
            }
        }
        out.push_str("\n## Transkrip\n\n");
        for s in &self.segments {
            out.push_str(&format!("{} {}: {}\n", timestamp(s.start), s.name, s.text));
        }
        out
    }

    /// Search hits as markdown, for saving or sharing the result of a
    /// [`Session::search`] without the whole transcript.
    pub fn render_search_markdown(&self, query: &str) -> String {
        let hits = self.search(query);
        let mut out = format!("## Hasil pencarian: {}\n\n", query.trim());
        if hits.is_empty() {
            out.push_str("Tidak ada ucapan yang cocok.\n");
        }
        for s in &hits {
            out.push_str(&format!(
                "- {} {}: {}\n",
                timestamp(s.start),
                s.name,
                s.text
            ));
        }
        out
    }

    /// One-click delete: every segment and alert, gone. Returns how many
    /// segments were removed.
    pub fn delete_all(&mut self) -> usize {
        let removed = self.segments.len();
        self.segments.clear();
        self.alerts.clear();
        removed
    }
}

// ---------------------------------------------------------------------------
// Speech-to-text engines: trait, honest none, external whisper.cpp
// ---------------------------------------------------------------------------

/// One raw piece of recognised speech, before attribution/filtering.
#[derive(Clone, Debug, PartialEq)]
pub struct RawSegment {
    pub start: Duration,
    pub end: Duration,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EngineStatus {
    Ready { name: String },
    Unavailable { reason: String },
}

#[derive(Debug)]
pub enum SttError {
    NoEngine,
    Io(std::io::Error),
    EngineFailed(String),
    BadAudio(String),
}

impl std::fmt::Display for SttError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SttError::NoEngine => write!(f, "{NO_ENGINE_MESSAGE}"),
            SttError::Io(e) => write!(f, "{e}"),
            SttError::EngineFailed(m) => write!(f, "engine transkrip gagal: {m}"),
            SttError::BadAudio(m) => write!(f, "file audio tidak terbaca: {m}"),
        }
    }
}
impl std::error::Error for SttError {}
impl From<std::io::Error> for SttError {
    fn from(e: std::io::Error) -> Self {
        SttError::Io(e)
    }
}

/// A local speech-to-text engine. Implementations must run entirely on
/// this PC; there is deliberately no network engine.
pub trait SttEngine {
    fn status(&self) -> EngineStatus;
    /// Transcribe a 16 kHz mono WAV file (the import path prepares it).
    fn transcribe_16k_wav(&self, path: &Path, language: &str) -> Result<Vec<RawSegment>, SttError>;
}

/// The default: no bundled engine, stated plainly. Transcription attempts
/// fail with the gate explanation instead of returning invented text.
pub struct NoEngine;

impl SttEngine for NoEngine {
    fn status(&self) -> EngineStatus {
        EngineStatus::Unavailable {
            reason: NO_ENGINE_MESSAGE.to_string(),
        }
    }
    fn transcribe_16k_wav(
        &self,
        _path: &Path,
        _language: &str,
    ) -> Result<Vec<RawSegment>, SttError> {
        Err(SttError::NoEngine)
    }
}

/// A user-installed whisper.cpp (`whisper-cli`) plus a ggml model they
/// chose. Runs as a child process with fixed arguments — no shell, paths
/// passed as single arguments — and reads its JSON output. This is the
/// "proses lokal bila engine ada" path; the in-app engine installs only
/// after explicit consent (~199 MB), never silently.
pub struct ExternalWhisperCpp {
    pub program: PathBuf,
    pub model: PathBuf,
}

impl ExternalWhisperCpp {
    pub fn new(program: PathBuf, model: PathBuf) -> Self {
        Self { program, model }
    }
}

impl SttEngine for ExternalWhisperCpp {
    fn status(&self) -> EngineStatus {
        if !self.program.is_file() {
            return EngineStatus::Unavailable {
                reason: format!("whisper.cpp tidak ditemukan di {}", self.program.display()),
            };
        }
        if !self.model.is_file() {
            return EngineStatus::Unavailable {
                reason: format!("model whisper tidak ditemukan di {}", self.model.display()),
            };
        }
        EngineStatus::Ready {
            name: format!(
                "whisper.cpp lokal ({})",
                self.model.file_name().unwrap_or_default().to_string_lossy()
            ),
        }
    }

    fn transcribe_16k_wav(&self, path: &Path, language: &str) -> Result<Vec<RawSegment>, SttError> {
        if let EngineStatus::Unavailable { .. } = self.status() {
            return Err(SttError::NoEngine);
        }
        let out_base = path.with_extension("whisper-out");
        let output = std::process::Command::new(&self.program)
            .arg("-m")
            .arg(&self.model)
            .arg("-f")
            .arg(path)
            .arg("-l")
            .arg(language)
            .arg("-oj")
            .arg("-of")
            .arg(&out_base)
            .output()?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let tail: String = stderr
                .chars()
                .rev()
                .take(400)
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            return Err(SttError::EngineFailed(tail.trim().to_string()));
        }
        // whisper.cpp appends .json to the -of base; it does not replace
        // an extension.
        let json_path = PathBuf::from(format!("{}.json", out_base.display()));
        let raw = std::fs::read_to_string(&json_path)?;
        let _ = std::fs::remove_file(&json_path);
        parse_whisper_json(&raw)
    }
}

/// whisper.cpp `-oj` output: `{"transcription":[{"offsets":{"from":ms,
/// "to":ms},"text":"..."}]}`. Also accepts `timestamps` strings.
pub fn parse_whisper_json(raw: &str) -> Result<Vec<RawSegment>, SttError> {
    let value: serde_json::Value = serde_json::from_str(raw)
        .map_err(|e| SttError::EngineFailed(format!("output engine bukan JSON: {e}")))?;
    let items = value
        .get("transcription")
        .and_then(|t| t.as_array())
        .ok_or_else(|| SttError::EngineFailed("output engine tanpa daftar transkrip".into()))?;
    let mut segments = Vec::new();
    for item in items {
        let text = item
            .get("text")
            .and_then(|t| t.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if text.is_empty() {
            continue;
        }
        let ms = |key: &str| {
            item.get("offsets")
                .and_then(|o| o.get(key))
                .and_then(|v| v.as_u64())
                .unwrap_or(0)
        };
        segments.push(RawSegment {
            start: Duration::from_millis(ms("from")),
            end: Duration::from_millis(ms("to")),
            text,
        });
    }
    Ok(segments)
}

// ---------------------------------------------------------------------------
// Import a recording file: WAV -> 16 kHz mono -> engine -> attributed notes
// ---------------------------------------------------------------------------

/// Read a PCM16 or float32 WAV (mono or stereo), downmix to mono f32.
pub fn read_wav_mono(path: &Path) -> Result<(u32, Vec<f32>), SttError> {
    let bytes = std::fs::read(path)?;
    let bad = |m: &str| SttError::BadAudio(m.to_string());
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(bad("bukan file WAV"));
    }
    let u16le = |at: usize| u16::from_le_bytes([bytes[at], bytes[at + 1]]);
    let u32le =
        |at: usize| u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
    let (mut format, mut channels, mut rate, mut bits) = (0u16, 0u16, 0u32, 0u16);
    let mut data: Option<&[u8]> = None;
    let mut at = 12usize;
    while at + 8 <= bytes.len() {
        let size = u32le(at + 4) as usize;
        let body = at + 8;
        if body + size > bytes.len() {
            return Err(bad("chunk WAV terpotong"));
        }
        match &bytes[at..at + 4] {
            b"fmt " if size >= 16 => {
                format = u16le(body);
                channels = u16le(body + 2);
                rate = u32le(body + 4);
                bits = u16le(body + 14);
            }
            b"data" => data = Some(&bytes[body..body + size]),
            _ => {}
        }
        at = body + size + (size % 2);
    }
    let data = data.ok_or_else(|| bad("WAV tanpa data audio"))?;
    if channels == 0 || rate == 0 {
        return Err(bad("WAV tanpa format yang jelas"));
    }
    let ch = usize::from(channels);
    let mut mono = Vec::new();
    match (format, bits) {
        (1, 16) => {
            for frame in data.chunks_exact(2 * ch) {
                let sum: f32 = frame
                    .chunks_exact(2)
                    .map(|b| f32::from(i16::from_le_bytes([b[0], b[1]])) / 32768.0)
                    .sum();
                mono.push(sum / ch as f32);
            }
        }
        (3, 32) => {
            for frame in data.chunks_exact(4 * ch) {
                let sum: f32 = frame
                    .chunks_exact(4)
                    .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                    .sum();
                mono.push(sum / ch as f32);
            }
        }
        _ => return Err(bad("hanya WAV PCM 16-bit atau float 32-bit yang didukung")),
    }
    Ok((rate, mono))
}

/// Linear resample to 16 kHz. Speech recognition does not need better;
/// the recording file itself is never modified.
pub fn resample_16k(rate: u32, samples: &[f32]) -> Vec<f32> {
    if rate == 16_000 || samples.is_empty() {
        return samples.to_vec();
    }
    let out_len = (samples.len() as u64 * 16_000 / u64::from(rate.max(1))) as usize;
    let step = f64::from(rate) / 16_000.0;
    (0..out_len)
        .map(|i| {
            let pos = i as f64 * step;
            let idx = pos.floor() as usize;
            let frac = (pos - idx as f64) as f32;
            let a = samples[idx.min(samples.len() - 1)];
            let b = samples[(idx + 1).min(samples.len() - 1)];
            a + (b - a) * frac
        })
        .collect()
}

/// Write a 16 kHz mono PCM16 WAV (the engine's input shape).
pub fn write_wav_16k(path: &Path, samples: &[f32]) -> Result<(), SttError> {
    let data_bytes = (samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + samples.len() * 2);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&16_000u32.to_le_bytes());
    out.extend_from_slice(&32_000u32.to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for &s in samples {
        let v = if s.is_finite() {
            s.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        out.extend_from_slice(&((v * 32767.0).round() as i16).to_le_bytes());
    }
    std::fs::write(path, out)?;
    Ok(())
}

/// Import one recording file and note it as `speaker` (a per-participant
/// file keeps certain attribution; a room file is noted under whoever the
/// user picks, and the panel must say that). The session must already be
/// on — importing is also a manual act, never a background scan.
/// Returns the noted segments (filter still applies).
pub fn import_file(
    session: &mut Session,
    engine: &dyn SttEngine,
    path: &Path,
    speaker: &Participant,
    language: &str,
) -> Result<Vec<Ingested>, SttError> {
    if let EngineStatus::Unavailable { .. } = engine.status() {
        return Err(SttError::NoEngine);
    }
    let (rate, mono) = read_wav_mono(path)?;
    let samples = resample_16k(rate, &mono);
    let temp = std::env::temp_dir().join(format!(
        "rustcord-transcript-{}-16k.wav",
        std::process::id()
    ));
    write_wav_16k(&temp, &samples)?;
    let raw = engine.transcribe_16k_wav(&temp, language);
    let _ = std::fs::remove_file(&temp);
    let raw = raw?;
    Ok(raw
        .into_iter()
        .filter_map(|r| session.ingest(speaker, r.start, r.end, &r.text))
        .collect())
}

/// One file's outcome in a batch transcription. A failure is reported
/// for that file only; the rest of the batch still runs.
#[derive(Clone, Debug, PartialEq)]
pub struct TranscribeFileResult {
    pub participant: Participant,
    pub path: PathBuf,
    pub noted: Vec<Ingested>,
    /// Honest per-file error text; `None` when the file was processed
    /// (a filtered-out participant notes zero segments without error).
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct BatchTranscribeReport {
    pub results: Vec<TranscribeFileResult>,
}

impl BatchTranscribeReport {
    pub fn total_noted(&self) -> usize {
        self.results.iter().map(|r| r.noted.len()).sum()
    }
    pub fn failures(&self) -> usize {
        self.results.iter().filter(|r| r.error.is_some()).count()
    }
}

/// Transcribe one recording file per participant, sequentially, right
/// after recording stops: each file keeps its owner's attribution, a
/// broken file is reported and skipped, and the session's segments end
/// up sorted by start time across all participants (ingest sorts).
/// The session must already be on, like [`import_file`].
pub fn transcribe_files(
    session: &mut Session,
    engine: &dyn SttEngine,
    files: &[(Participant, PathBuf)],
    language: &str,
) -> BatchTranscribeReport {
    let mut results = Vec::with_capacity(files.len());
    for (participant, path) in files {
        let (noted, error) = if !session.is_on() {
            (
                Vec::new(),
                Some("sesi transkrip belum dinyalakan".to_string()),
            )
        } else {
            match import_file(session, engine, path, participant, language) {
                Ok(noted) => (noted, None),
                Err(e) => (Vec::new(), Some(e.to_string())),
            }
        };
        results.push(TranscribeFileResult {
            participant: participant.clone(),
            path: path.clone(),
            noted,
            error,
        });
    }
    BatchTranscribeReport { results }
}

// ---------------------------------------------------------------------------
// Plugin registration surface
// ---------------------------------------------------------------------------

/// Setting keys for the optional external engine. Both empty (the
/// default) is [`NoEngine`] until the in-app engine is installed with
/// the user's explicit consent (~199 MB download).
pub const WHISPER_CLI: &str = "whisperCli";
pub const WHISPER_MODEL: &str = "whisperModel";

/// The engine the settings name: both paths set means the user's own
/// whisper.cpp + model; either empty means no engine, stated honestly.
pub fn engine_from_settings(settings: &PluginSettings) -> Box<dyn SttEngine + Send> {
    let program = settings.text(WHISPER_CLI).trim().to_string();
    let model = settings.text(WHISPER_MODEL).trim().to_string();
    if program.is_empty() || model.is_empty() {
        Box::new(NoEngine)
    } else {
        Box::new(ExternalWhisperCpp::new(
            PathBuf::from(program),
            PathBuf::from(model),
        ))
    }
}

pub struct MeetingTranscript;

impl Plugin for MeetingTranscript {
    fn meta(&self) -> PluginMeta {
        PluginMeta {
            id: ID,
            name: "Meeting Transcript",
            description: "Local meeting notes from the voice panel: record your own mic, the room, or one file per participant, and note who said what with timestamps, machine-marked decisions, tasks and questions, a speaker timeline with talk share, a call recap, transcript search, and keyword alerts when your name is mentioned. Recording and noting start only from your click, stop when you leave voice, and stay on this PC with one-click delete. No speech engine is bundled: install the local engine in-app only with your explicit consent (about a 199 MB download, stated before it starts), or point the settings at a whisper.cpp and model you already have. Nothing downloads without that consent, and transcription always runs on this PC.",
            authors: &["RustCord"],
            vencord_equivalent: None,
            default_enabled: false,
            category: Category::VoiceAndVideo,
        }
    }

    fn settings(&self) -> Vec<SettingDef> {
        vec![
            SettingDef::bool("alertOwnName", "Alert when my name is mentioned", "Show an alert when a noted speaker says your display name.", true),
            SettingDef::text("keywords", "Keyword alerts", "Extra words to alert on, separated by commas (for example: deadline, deploy, anggaran).", "deadline, deploy", false),
            SettingDef::text(WHISPER_CLI, "whisper.cpp program (optional)", "Path to a whisper-cli program you already have, for transcribing recording files locally. Leave empty to use the in-app engine, which installs only after your explicit consent to about a 199 MB download; nothing downloads without that consent.", "", false),
            SettingDef::text(WHISPER_MODEL, "whisper model (optional)", "Path to a ggml whisper model you already have (for Indonesian, small or larger). Leave empty to use the model from the in-app install you explicitly consented to (about 199 MB total).", "", false),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raka() -> Participant {
        Participant {
            user_id: 1,
            name: "Raka".into(),
        }
    }
    fn riko() -> Participant {
        Participant {
            user_id: 2,
            name: "Riko".into(),
        }
    }
    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    fn session() -> Session {
        let mut s = Session::new();
        s.start_manual(TranscriptConfig {
            own_name: "Raka".into(),
            keywords: vec!["deploy".into()],
            ..Default::default()
        });
        s
    }

    #[test]
    fn off_or_filtered_speakers_are_never_stored() {
        let mut s = Session::new();
        assert!(
            s.ingest(&riko(), secs(0), secs(2), "halo").is_none(),
            "off by default"
        );
        s.start_manual(TranscriptConfig {
            filter: ParticipantFilter::Only(HashSet::from([2])),
            ..Default::default()
        });
        assert!(s
            .ingest(&raka(), secs(0), secs(2), "aku tidak dicatat")
            .is_none());
        assert!(
            s.ingest(&riko(), secs(2), secs(4), "   ").is_none(),
            "blank dropped"
        );
        assert!(s.ingest(&riko(), secs(4), secs(6), "aku dicatat").is_some());
        assert_eq!(s.segments().len(), 1);
        assert_eq!(s.segments()[0].name, "Riko");
        // Empty Only set notes nobody, exactly as the checkboxes show.
        s.reconfigure(TranscriptConfig {
            filter: ParticipantFilter::Only(HashSet::new()),
            ..Default::default()
        });
        assert!(s.ingest(&riko(), secs(6), secs(8), "sepi").is_none());
        // Leaving voice stops noting; notes remain until deleted.
        s.reconfigure(TranscriptConfig::default());
        s.on_voice_left();
        assert!(!s.is_on());
        assert!(s
            .ingest(&riko(), secs(8), secs(9), "sudah keluar")
            .is_none());
        assert_eq!(s.segments().len(), 1);
    }

    #[test]
    fn attribution_is_the_stream_owner_not_the_text() {
        let mut s = session();
        // Riko quoting Raka is still Riko's segment.
        let got = s
            .ingest(
                &riko(),
                secs(65),
                secs(70),
                "kata Raka kemarin kita deploy Jumat",
            )
            .unwrap();
        assert_eq!(got.segment.user_id, 2);
        assert_eq!(timestamp(got.segment.start), "[01:05]");
        assert_eq!(timestamp(secs(3723)), "[1:02:03]");
    }

    #[test]
    fn summary_marks_decisions_tasks_and_speakers() {
        let mut s = session();
        s.ingest(&raka(), secs(0), secs(5), "kita bahas jadwal rilis dulu")
            .unwrap();
        s.ingest(
            &riko(),
            secs(5),
            secs(12),
            "keputusan: kita pakai jadwal Jumat, sudah disepakati semua",
        )
        .unwrap();
        s.ingest(
            &raka(),
            secs(12),
            secs(20),
            "tugas untuk Riko: tolong kerjakan catatan rilis sebelum deadline Kamis",
        )
        .unwrap();
        s.ingest(&riko(), secs(20), secs(24), "siap, nanti aku follow up")
            .unwrap();
        let summary = s.summary();
        assert_eq!(summary.decisions.len(), 1);
        assert_eq!(summary.decisions[0].name, "Riko");
        assert_eq!(summary.tasks.len(), 2);
        let first_task = &summary.tasks[0];
        assert!(first_task.marks.contains(&Mark::Task {
            assignee: Some("Riko".into())
        }));
        assert_eq!(summary.speakers[0].0, "Raka"); // 13s vs 11s
        assert_eq!(summary.speakers[0].2, 2);
        let md = s.render_markdown("rapat-mingguan");
        assert!(md.contains("ditandai mesin, periksa lagi"));
        assert!(md.contains("### Keputusan"));
        assert!(md.contains("- [ ] [00:12] Raka (untuk Riko):"));
        assert!(md.contains("[00:05] Riko: keputusan:"));
        // Ordinary chatter is not marked.
        assert!(classify("cuacanya enak ya hari ini").is_empty());
        assert_eq!(
            classify("@Riko tolong kerjakan ini"),
            vec![Mark::Task {
                assignee: Some("Riko".into())
            }]
        );
    }

    #[test]
    fn keyword_alerts_fire_on_name_and_keywords_not_substrings() {
        let mut s = session();
        let hit = s
            .ingest(&riko(), secs(3), secs(6), "Raka, deploy-nya kapan?")
            .unwrap();
        let words: Vec<&str> = hit.alerts.iter().map(|a| a.keyword.as_str()).collect();
        assert_eq!(words, vec!["deploy", "raka"]);
        assert_eq!(s.alerts().len(), 2);
        // "berakar" contains "raka" but is not the name.
        let miss = s
            .ingest(&riko(), secs(6), secs(8), "pohonnya berakar kuat")
            .unwrap();
        assert!(miss.alerts.is_empty());
        assert!(keyword_hit("halo RAKA!", "raka"));
        assert!(!keyword_hit("rakasa", "raka"));
    }

    #[test]
    fn delete_all_clears_segments_and_alerts() {
        let mut s = session();
        s.ingest(&riko(), secs(0), secs(2), "Raka halo").unwrap();
        assert_eq!(s.delete_all(), 1);
        assert!(s.segments().is_empty() && s.alerts().is_empty() && s.summary().is_empty());
        assert_eq!(s.delete_all(), 0);
    }

    #[test]
    fn no_engine_is_honest_and_never_invents_text() {
        let engine = NoEngine;
        assert!(matches!(engine.status(), EngineStatus::Unavailable { .. }));
        let err = engine
            .transcribe_16k_wav(Path::new("x.wav"), "id")
            .unwrap_err();
        assert!(matches!(err, SttError::NoEngine));
        assert!(err.to_string().contains("Belum ada engine"));
        // The gate data itself: tiny/base are the rejected sizes.
        assert_eq!(STT_GATE[0].wer_id_fleurs, 51.7);
        assert_eq!(STT_GATE[2].disk_mb, 466);
    }

    struct FakeEngine;
    impl SttEngine for FakeEngine {
        fn status(&self) -> EngineStatus {
            EngineStatus::Ready {
                name: "fake".into(),
            }
        }
        fn transcribe_16k_wav(
            &self,
            path: &Path,
            _language: &str,
        ) -> Result<Vec<RawSegment>, SttError> {
            // The import path must hand over a real 16 kHz WAV.
            let (rate, samples) = read_wav_mono(path)?;
            assert_eq!(rate, 16_000);
            assert_eq!(samples.len(), 16_000);
            Ok(vec![
                RawSegment {
                    start: secs(0),
                    end: secs(2),
                    text: "keputusan kita deploy Jumat".into(),
                },
                RawSegment {
                    start: secs(2),
                    end: secs(4),
                    text: "tugas untuk Raka selesaikan catatan".into(),
                },
            ])
        }
    }

    #[test]
    fn import_resamples_48k_recording_and_attributes_to_speaker() {
        let dir = std::env::temp_dir().join(format!("rustcord-transcript-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // A 1 s 48 kHz mono PCM16 file, like record.rs writes.
        let path = dir.join("rapat-room.wav");
        let samples: Vec<f32> = (0..48_000).map(|i| 0.3 * (i as f32 * 0.05).sin()).collect();
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + 96_000u32).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&48_000u32.to_le_bytes());
        bytes.extend_from_slice(&96_000u32.to_le_bytes());
        bytes.extend_from_slice(&2u16.to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&96_000u32.to_le_bytes());
        for s in &samples {
            bytes.extend_from_slice(&((*s * 32767.0) as i16).to_le_bytes());
        }
        std::fs::write(&path, bytes).unwrap();

        let mut s = session();
        let noted = import_file(&mut s, &FakeEngine, &path, &riko(), "id").unwrap();
        assert_eq!(noted.len(), 2);
        assert!(noted.iter().all(|n| n.segment.name == "Riko"));
        assert_eq!(s.summary().decisions.len(), 1);
        assert_eq!(s.summary().tasks.len(), 1);
        // Without an engine the same import refuses, storing nothing.
        let mut s2 = session();
        assert!(matches!(
            import_file(&mut s2, &NoEngine, &path, &riko(), "id"),
            Err(SttError::NoEngine)
        ));
        assert!(s2.segments().is_empty());
        // Garbage audio is an error, not empty notes.
        let junk = dir.join("junk.wav");
        std::fs::write(&junk, b"not audio").unwrap();
        assert!(matches!(
            import_file(&mut s, &FakeEngine, &junk, &riko(), "id"),
            Err(SttError::BadAudio(_))
        ));
    }

    #[test]
    fn whisper_json_parsing_and_external_engine_status() {
        let raw = r#"{"transcription":[{"offsets":{"from":0,"to":2500},"text":" halo semua "},{"offsets":{"from":2500,"to":4000},"text":"  "}]}"#;
        let segments = parse_whisper_json(raw).unwrap();
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].end, Duration::from_millis(2500));
        assert_eq!(segments[0].text, "halo semua");
        assert!(parse_whisper_json("{}").is_err());

        let missing = ExternalWhisperCpp::new(
            PathBuf::from("/tidak/ada/whisper-cli"),
            PathBuf::from("/tidak/ada/model.bin"),
        );
        assert!(matches!(missing.status(), EngineStatus::Unavailable { .. }));
        assert!(matches!(
            missing.transcribe_16k_wav(Path::new("x.wav"), "id"),
            Err(SttError::NoEngine)
        ));
    }

    /// The external adapter against a fake whisper-cli script: proves the
    /// argument shape and JSON handoff without a real model.
    #[cfg(unix)]
    #[test]
    fn external_whisper_cpp_adapter_runs_local_binary() {
        use std::os::unix::fs::PermissionsExt;
        let dir =
            std::env::temp_dir().join(format!("rustcord-whisper-fake-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let program = dir.join("whisper-cli");
        // Writes <out>.json next to the -of argument, like whisper.cpp.
        std::fs::write(
            &program,
            "#!/bin/sh\nout=\"\"\nprev=\"\"\nfor a in \"$@\"; do if [ \"$prev\" = \"-of\" ]; then out=\"$a\"; fi; prev=\"$a\"; done\nprintf '%s' '{\"transcription\":[{\"offsets\":{\"from\":1000,\"to\":3000},\"text\":\"sepakat kita mulai\"}]}' > \"$out.json\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let model = dir.join("ggml-small.bin");
        std::fs::write(&model, b"fake").unwrap();
        let wav = dir.join("in.wav");
        write_wav_16k(&wav, &vec![0.0; 16_000]).unwrap();

        let engine = ExternalWhisperCpp::new(program, model);
        assert!(matches!(engine.status(), EngineStatus::Ready { .. }));
        let segments = engine.transcribe_16k_wav(&wav, "id").unwrap();
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].text, "sepakat kita mulai");
        assert_eq!(segments[0].start, secs(1));
    }

    #[test]
    fn it_is_registered_once_and_off_by_default() {
        let mut found = crate::plugins::builtin()
            .into_iter()
            .map(|p| p.meta())
            .filter(|m| m.id == ID);
        let meta = found.next().expect("registered");
        assert!(!meta.default_enabled);
        assert_eq!(meta.category, Category::VoiceAndVideo);
        assert!(found.next().is_none());
    }

    #[test]
    fn questions_are_marked_narrowly() {
        assert_eq!(classify("deploy-nya kapan?"), vec![Mark::Question]);
        assert_eq!(classify("apakah jadwalnya berubah"), vec![Mark::Question]);
        assert_eq!(
            classify("bagaimana cara rollback-nya"),
            vec![Mark::Question]
        );
        assert_eq!(
            classify("tolong jawab pertanyaan soal anggaran tadi"),
            vec![Mark::Question]
        );
        // Declarative uses are not questions.
        assert!(classify("kapan-kapan kita bahas lagi").is_empty());
        assert!(classify("siapa saja boleh ikut rapat ini").is_empty());
        assert!(classify("jadwalnya sudah jelas untuk semua").is_empty());
        let mut s = session();
        s.ingest(&riko(), secs(0), secs(3), "kapan deploy berikutnya?")
            .unwrap();
        s.ingest(&raka(), secs(3), secs(6), "Jumat pagi").unwrap();
        let summary = s.summary();
        assert_eq!(summary.questions.len(), 1);
        assert_eq!(summary.questions[0].name, "Riko");
        let md = s.render_markdown("tanya");
        assert!(md.contains("### Pertanyaan"));
        assert!(md.contains("pertanyaan: 1"));
    }

    #[test]
    fn search_is_wordish_and_case_insensitive() {
        let mut s = session();
        s.ingest(&raka(), secs(0), secs(3), "kita Deploy Jumat pagi")
            .unwrap();
        s.ingest(&riko(), secs(3), secs(6), "deployment-nya menunggu")
            .unwrap();
        s.ingest(&riko(), secs(6), secs(9), "deploy ulang bila gagal")
            .unwrap();
        let hits = s.search("DEPLOY");
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].name, "Raka");
        assert_eq!(s.search("dep").len(), 0);
        assert_eq!(s.search("deploy jumat").len(), 1, "phrase match");
        assert!(s.search("   ").is_empty());
        assert!(s.search("tidakada").is_empty());
        let md = s.render_search_markdown("deploy");
        assert!(md.contains("## Hasil pencarian: deploy"));
        assert!(md.contains("[00:00] Raka: kita Deploy Jumat pagi"));
    }

    #[test]
    fn timeline_merges_turns_share_longest_and_overlap() {
        let mut s = session();
        // Raka: 0-10 (two touching segments = one turn), 20-25.
        s.ingest(&raka(), secs(0), secs(6), "pembuka rapat deploy")
            .unwrap();
        s.ingest(&raka(), secs(6), secs(10), "lanjut deploy deploy")
            .unwrap();
        s.ingest(&raka(), secs(20), secs(25), "penutup deploy")
            .unwrap();
        // Riko: 8-14, overlapping Raka 8-10 (2 s), then 70-75 after a
        // 45 s silence gap (25 -> 70).
        s.ingest(&riko(), secs(8), secs(14), "setuju deploy Jumat")
            .unwrap();
        s.ingest(
            &riko(),
            secs(70),
            secs(75),
            "satu lagi soal anggaran anggaran",
        )
        .unwrap();

        let timeline = s.speaker_timeline();
        assert_eq!(timeline.len(), 2);
        let raka_t = &timeline[0];
        assert_eq!(raka_t.name, "Raka");
        assert_eq!(
            raka_t.intervals,
            vec![(secs(0), secs(10)), (secs(20), secs(25))]
        );
        assert_eq!(raka_t.talk_seconds, 15.0);
        assert_eq!(raka_t.turn_count, 2);
        assert_eq!(raka_t.segment_count, 3);
        assert_eq!(raka_t.longest_turn_seconds, 10.0);
        assert_eq!(raka_t.overlap_seconds, 2.0);
        let riko_t = &timeline[1];
        assert_eq!(riko_t.talk_seconds, 11.0);
        assert_eq!(riko_t.overlap_seconds, 2.0);
        assert!((raka_t.talk_share + riko_t.talk_share - 1.0).abs() < 1e-9);
        assert!((raka_t.talk_share - 15.0 / 26.0).abs() < 1e-9);
        assert_eq!(s.overlap_seconds(), 2.0);

        let recap = s.recap();
        assert_eq!(recap.start, Some(secs(0)));
        assert_eq!(recap.end, Some(secs(75)));
        assert_eq!(recap.duration_seconds, 75.0);
        assert_eq!(recap.participants, vec!["Raka", "Riko"]);
        assert_eq!(recap.participant_count, 2);
        assert_eq!(recap.segment_count, 5);
        assert_eq!(recap.total_talk_seconds, 26.0);
        assert_eq!(recap.overlap_seconds, 2.0);
        assert_eq!(recap.silence_gaps.len(), 1);
        assert_eq!(recap.silence_gaps[0].start, secs(25));
        assert_eq!(recap.silence_gaps[0].end, secs(70));
        assert_eq!(recap.silence_gaps[0].seconds, 45.0);
        // deploy x5, anggaran x2; deterministic order, names excluded.
        assert_eq!(
            recap.top_keywords,
            vec![("deploy".to_string(), 5), ("anggaran".to_string(), 2)]
        );
        let md = s.render_markdown("rapat");
        assert!(md.contains("## Rekap panggilan"));
        assert!(md.contains("### Linimasa pembicara"));
        assert!(md.contains("57.7% waktu bicara"));
        assert!(md.contains("[00:25] sampai [01:10] (45 detik)"));
    }

    #[test]
    fn recap_of_empty_session_is_zero_not_invented() {
        let s = session();
        let recap = s.recap();
        assert_eq!(recap, CallRecap::default());
        assert!(s.speaker_timeline().is_empty());
        assert!(s.render_markdown("kosong").contains("Belum ada ucapan"));
    }

    /// Returns segments at decreasing offsets per call, so batch order
    /// differs from time order and the sort has something to prove.
    struct BatchFakeEngine(std::cell::Cell<u64>);
    impl SttEngine for BatchFakeEngine {
        fn status(&self) -> EngineStatus {
            EngineStatus::Ready {
                name: "batch-fake".into(),
            }
        }
        fn transcribe_16k_wav(
            &self,
            _path: &Path,
            _language: &str,
        ) -> Result<Vec<RawSegment>, SttError> {
            let at = self.0.get();
            self.0.set(at.saturating_sub(10));
            Ok(vec![RawSegment {
                start: secs(at),
                end: secs(at + 2),
                text: format!("ucapan di detik {at}"),
            }])
        }
    }

    #[test]
    fn batch_transcribe_continues_past_bad_file_and_sorts() {
        let dir =
            std::env::temp_dir().join(format!("rustcord-transcript-batch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let raka_wav = dir.join("raka.wav");
        let riko_wav = dir.join("riko.wav");
        write_wav_16k(&raka_wav, &vec![0.0; 16_000]).unwrap();
        write_wav_16k(&riko_wav, &vec![0.0; 16_000]).unwrap();
        let junk = dir.join("junk.wav");
        std::fs::write(&junk, b"bukan audio").unwrap();

        let mut s = session();
        let engine = BatchFakeEngine(std::cell::Cell::new(10));
        let report = transcribe_files(
            &mut s,
            &engine,
            &[
                (raka(), raka_wav.clone()),
                (riko(), junk),
                (riko(), riko_wav),
            ],
            "id",
        );
        assert_eq!(report.results.len(), 3);
        assert_eq!(report.total_noted(), 2);
        assert_eq!(report.failures(), 1);
        assert!(report.results[0].error.is_none());
        assert!(
            report.results[1]
                .error
                .as_deref()
                .is_some_and(|e| e.contains("tidak terbaca")),
            "bad file reported honestly: {:?}",
            report.results[1].error
        );
        assert!(report.results[2].error.is_none(), "batch continued");
        // Raka ingested at 10 s first, Riko at 0 s second; notes sorted.
        let starts: Vec<Duration> = s.segments().iter().map(|seg| seg.start).collect();
        assert_eq!(starts, vec![secs(0), secs(10)]);
        assert_eq!(s.segments()[0].name, "Riko");
        // Session off: every file errors, nothing noted, no panic.
        let mut off = Session::new();
        let report = transcribe_files(&mut off, &engine, &[(raka(), raka_wav)], "id");
        assert_eq!(report.failures(), 1);
        assert!(off.segments().is_empty());
    }

    #[test]
    fn description_states_in_app_install_consent_and_size() {
        let meta = MeetingTranscript.meta();
        assert!(meta.description.contains("199 MB"), "{}", meta.description);
        assert!(meta.description.contains("explicit consent"));
        assert!(!meta.description.contains("never downloads"));
        for setting in MeetingTranscript.settings() {
            let text = format!("{setting:?}");
            assert!(!text.contains("never downloads"), "{text}");
        }
        assert!(NO_ENGINE_MESSAGE.contains("199 MB"));
        assert!(NO_ENGINE_MESSAGE.contains("persetujuan eksplisit"));
    }

    #[test]
    fn empty_whisper_settings_mean_no_engine() {
        let mut settings = PluginSettings::new(MeetingTranscript.settings(), Default::default());
        // Both empty by default: NoEngine, with the gate explanation.
        match engine_from_settings(&settings).status() {
            EngineStatus::Unavailable { reason } => assert_eq!(reason, NO_ENGINE_MESSAGE),
            ready => panic!("empty settings must not invent an engine: {ready:?}"),
        }
        // Only one path set is still no engine.
        settings.set(WHISPER_CLI, crate::SettingValue::Text("whisper-cli".into()));
        assert!(matches!(
            engine_from_settings(&settings).status(),
            EngineStatus::Unavailable { .. }
        ));
        // Both set but missing on disk: unavailable, naming the program.
        settings.set(
            WHISPER_MODEL,
            crate::SettingValue::Text("ggml-small.bin".into()),
        );
        match engine_from_settings(&settings).status() {
            EngineStatus::Unavailable { reason } => {
                assert!(reason.contains("whisper-cli"), "{reason}")
            }
            ready => panic!("missing files must not read as ready: {ready:?}"),
        }
    }
}
