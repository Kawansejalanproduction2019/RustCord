//! Local voice recording for a meeting: own microphone, the mixed room, or
//! one file per participant, as plain WAV on this PC.
//!
//! Privacy shape, by construction:
//! - There is no auto-start. The only way in is [`Recorder::start_manual`],
//!   which the panel calls from an explicit click; joining a voice channel
//!   never starts a recording.
//! - While recording, [`Recorder::status`] says so (source, elapsed, files),
//!   so the panel can keep a clear indicator lit the whole time.
//! - Leaving voice stops it: the coordinator calls
//!   [`Recorder::on_voice_left`], which finalises the files exactly like a
//!   manual stop. It is idempotent, so a double leave/disconnect is safe.
//! - Nothing leaves the disk: no upload, no network, no telemetry here.
//!
//! Audio shape: the call's own frames, 48 kHz mono `f32` (the mixer's
//! [`crate::Frame`] is `[f32; 960]`, 20 ms). Files are 16-bit PCM WAV,
//! about 345 MB per hour per file, so per-participant recording of a long
//! meeting is a deliberate choice, not a default. A file stops accepting
//! audio before the classic WAV 4 GiB size fields would overflow and
//! reports itself truncated instead of writing a corrupt header.
//!
//! Alignment: every `push_*` carries the frame's position on the session
//! clock (`at_sample`, samples since recording started). A participant who
//! starts talking late, or joins mid-meeting, gets silence padded up to
//! their first frame, so per-participant files line up sample for sample
//! and can be dropped into an editor together. Frames that arrive behind
//! what a file already holds are trimmed, never duplicated.
//!
//! Integration (coordinator, see docs/fork11-record-transcript.md):
//! declare `pub mod record;` in `lib.rs`, tap own-mic frames, the mixed
//! room frame and each participant's decoded frame before mixing, and
//! call `on_voice_left` on every leave/disconnect path.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The call's sample rate. Recording keeps it; transcription resamples.
pub const SAMPLE_RATE: u32 = 48_000;
/// One voice frame: 20 ms at [`SAMPLE_RATE`].
pub const FRAME_SAMPLES: usize = 960;
/// Bytes per hour of one recorded file (16-bit mono at 48 kHz).
pub const BYTES_PER_HOUR: u64 = SAMPLE_RATE as u64 * 2 * 3600;
/// Default per-file ceiling, safely under the WAV u32 size fields.
pub const DEFAULT_MAX_FILE_BYTES: u64 = 3_800_000_000;

/// Which stream(s) a recording captures. Chosen in the panel before start;
/// it cannot change mid-recording.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordSource {
    /// Only the local microphone.
    Own,
    /// The mixed room (everyone else as heard, plus own mic if the
    /// coordinator feeds it into the room tap).
    Room,
    /// One WAV per participant, silence-padded to a shared clock.
    PerParticipant,
}

impl RecordSource {
    pub fn label(self) -> &'static str {
        match self {
            RecordSource::Own => "Own microphone",
            RecordSource::Room => "Room",
            RecordSource::PerParticipant => "Separate per participant",
        }
    }
    fn file_tag(self) -> &'static str {
        match self {
            RecordSource::Own => "sendiri",
            RecordSource::Room => "room",
            RecordSource::PerParticipant => "peserta",
        }
    }
}

/// Why a recording ended. Shown to the user; `LeftVoice` is the automatic
/// stop, the others are explicit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopReason {
    Manual,
    LeftVoice,
    PluginOff,
}

/// One person who may get their own file in per-participant mode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Participant {
    pub user_id: u64,
    pub name: String,
}

/// Everything a manual start needs. `started_unix_secs` and
/// `utc_offset_minutes` come from the app's clock so the file name carries
/// local wall time without this crate depending on a date library.
#[derive(Clone, Debug)]
pub struct RecordConfig {
    pub dir: PathBuf,
    pub channel_name: String,
    pub source: RecordSource,
    pub started_unix_secs: i64,
    pub utc_offset_minutes: i32,
    pub max_file_bytes: u64,
}

impl RecordConfig {
    pub fn new(
        dir: PathBuf,
        channel_name: impl Into<String>,
        source: RecordSource,
        started_unix_secs: i64,
        utc_offset_minutes: i32,
    ) -> Self {
        Self {
            dir,
            channel_name: channel_name.into(),
            source,
            started_unix_secs,
            utc_offset_minutes,
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
        }
    }
}

/// A finished (or in-progress) recording file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedFile {
    pub path: PathBuf,
    /// `Some` in per-participant mode, `None` for own/room.
    pub user_id: Option<u64>,
    pub name: String,
    pub samples: u64,
    /// The file hit its size ceiling and stopped accepting audio.
    pub truncated: bool,
}

impl RecordedFile {
    pub fn duration(&self) -> Duration {
        Duration::from_secs_f64(self.samples as f64 / SAMPLE_RATE as f64)
    }
}

/// What the panel indicator shows. `recording` is the whole truth: it is
/// true only between a successful manual start and a stop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordStatus {
    pub recording: bool,
    pub source: Option<RecordSource>,
    pub elapsed: Duration,
    pub files: Vec<RecordedFile>,
    pub last_stop: Option<StopReason>,
}

#[derive(Debug)]
pub enum RecordError {
    AlreadyRecording,
    Io(io::Error),
}

impl std::fmt::Display for RecordError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RecordError::AlreadyRecording => write!(f, "a recording is already running"),
            RecordError::Io(e) => write!(f, "{e}"),
        }
    }
}
impl std::error::Error for RecordError {}
impl From<io::Error> for RecordError {
    fn from(e: io::Error) -> Self {
        RecordError::Io(e)
    }
}

/// A file name safe on Windows and POSIX: letters, digits, `-`, `_`, `.`;
/// everything else becomes `-`, runs collapse, edges trim. Empty becomes
/// `voice`. Length-capped so channel + participant + stamp stays sane.
pub fn sanitize_name(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_alphanumeric() || ch == '_' || ch == '.' {
            out.push(ch);
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
        if out.chars().count() >= 48 {
            break;
        }
    }
    let trimmed = out.trim_matches(|c| c == '-' || c == '.').to_string();
    if trimmed.is_empty() {
        "voice".to_string()
    } else {
        trimmed
    }
}

/// `20261229-020310` from unix seconds at a fixed UTC offset. Pure civil
/// date conversion (Howard Hinnant's algorithm), no date crate.
pub fn stamp(unix_secs: i64, utc_offset_minutes: i32) -> String {
    let local = unix_secs + i64::from(utc_offset_minutes) * 60;
    let days = local.div_euclid(86_400);
    let secs = local.rem_euclid(86_400);
    let (h, m, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    // Civil from days since 1970-01-01.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    format!("{year:04}{month:02}{d:02}-{h:02}{m:02}{s:02}")
}

/// The base file name (no directory, no extension) for one stream:
/// `rapat-<channel>-<tag>[-<participant>]-<stamp>`.
pub fn file_stem(config: &RecordConfig, participant: Option<&Participant>) -> String {
    let channel = sanitize_name(&config.channel_name);
    let stamp = stamp(config.started_unix_secs, config.utc_offset_minutes);
    match participant {
        Some(p) => format!(
            "rapat-{channel}-{}-{}-{stamp}",
            config.source.file_tag(),
            sanitize_name(&p.name)
        ),
        None => format!("rapat-{channel}-{}-{stamp}", config.source.file_tag()),
    }
}

struct WavWriter {
    file: BufWriter<File>,
    path: PathBuf,
    user_id: Option<u64>,
    name: String,
    samples: u64,
    max_samples: u64,
    truncated: bool,
}

impl WavWriter {
    fn create(
        dir: &Path,
        stem: &str,
        user_id: Option<u64>,
        name: String,
        max_file_bytes: u64,
    ) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        // Never overwrite an earlier recording: -2, -3, ... on collision.
        let mut attempt = 1u32;
        let (path, file) = loop {
            let file_name = if attempt == 1 {
                format!("{stem}.wav")
            } else {
                format!("{stem}-{attempt}.wav")
            };
            let path = dir.join(file_name);
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(f) => break (path, f),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => attempt += 1,
                Err(e) => return Err(e),
            }
        };
        let mut writer = Self {
            file: BufWriter::with_capacity(64 * 1024, file),
            path,
            user_id,
            name,
            samples: 0,
            max_samples: max_file_bytes.saturating_sub(44) / 2,
            truncated: false,
        };
        writer.write_header(0)?;
        Ok(writer)
    }

    fn write_header(&mut self, data_bytes: u32) -> io::Result<()> {
        let byte_rate = SAMPLE_RATE * 2;
        let mut h = Vec::with_capacity(44);
        h.extend_from_slice(b"RIFF");
        h.extend_from_slice(&(36u32.wrapping_add(data_bytes)).to_le_bytes());
        h.extend_from_slice(b"WAVEfmt ");
        h.extend_from_slice(&16u32.to_le_bytes()); // fmt chunk size
        h.extend_from_slice(&1u16.to_le_bytes()); // PCM
        h.extend_from_slice(&1u16.to_le_bytes()); // mono
        h.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
        h.extend_from_slice(&byte_rate.to_le_bytes());
        h.extend_from_slice(&2u16.to_le_bytes()); // block align
        h.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
        h.extend_from_slice(b"data");
        h.extend_from_slice(&data_bytes.to_le_bytes());
        self.file.write_all(&h)
    }

    /// Append `samples` at session position `at_sample`, padding silence
    /// over any gap and trimming any overlap. Returns samples accepted.
    fn push_at(&mut self, at_sample: u64, samples: &[f32]) -> io::Result<u64> {
        if self.truncated {
            return Ok(0);
        }
        let mut start = at_sample;
        let mut slice = samples;
        if start < self.samples {
            let skip = (self.samples - start) as usize;
            if skip >= slice.len() {
                return Ok(0);
            }
            slice = &slice[skip..];
            start = self.samples;
        }
        if start > self.samples {
            self.write_silence(start - self.samples)?;
            if self.truncated {
                return Ok(0);
            }
        }
        self.write_pcm(slice)
    }

    fn write_silence(&mut self, mut count: u64) -> io::Result<()> {
        const ZEROS: [u8; 8192] = [0; 8192];
        while count > 0 {
            let room = self.max_samples.saturating_sub(self.samples);
            if room == 0 {
                self.truncated = true;
                return Ok(());
            }
            let n = count.min(room).min((ZEROS.len() / 2) as u64);
            self.file.write_all(&ZEROS[..(n * 2) as usize])?;
            self.samples += n;
            count -= n;
        }
        Ok(())
    }

    fn write_pcm(&mut self, samples: &[f32]) -> io::Result<u64> {
        let room = self.max_samples.saturating_sub(self.samples);
        if room == 0 {
            self.truncated = true;
            return Ok(0);
        }
        let take = (samples.len() as u64).min(room) as usize;
        if take < samples.len() {
            self.truncated = true;
        }
        // Stack buffer, no allocation on the audio path.
        let mut buf = [0u8; FRAME_SAMPLES * 2];
        for chunk in samples[..take].chunks(FRAME_SAMPLES) {
            for (i, &s) in chunk.iter().enumerate() {
                let v = if s.is_finite() {
                    s.clamp(-1.0, 1.0)
                } else {
                    0.0
                };
                buf[i * 2..i * 2 + 2]
                    .copy_from_slice(&((v * 32767.0).round() as i16).to_le_bytes());
            }
            self.file.write_all(&buf[..chunk.len() * 2])?;
        }
        self.samples += take as u64;
        Ok(take as u64)
    }

    fn finish(mut self) -> io::Result<RecordedFile> {
        let data_bytes = (self.samples * 2).min(u64::from(u32::MAX)) as u32;
        self.file.flush()?;
        let raw = self.file.get_mut();
        raw.seek(SeekFrom::Start(4))?;
        raw.write_all(&36u32.wrapping_add(data_bytes).to_le_bytes())?;
        raw.seek(SeekFrom::Start(40))?;
        raw.write_all(&data_bytes.to_le_bytes())?;
        raw.flush()?;
        Ok(RecordedFile {
            path: self.path,
            user_id: self.user_id,
            name: self.name,
            samples: self.samples,
            truncated: self.truncated,
        })
    }

    fn snapshot(&self) -> RecordedFile {
        RecordedFile {
            path: self.path.clone(),
            user_id: self.user_id,
            name: self.name.clone(),
            samples: self.samples,
            truncated: self.truncated,
        }
    }
}

struct Session {
    config: RecordConfig,
    writers: Vec<WavWriter>,
    /// Session clock: furthest sample position any stream has reached.
    clock: u64,
}

/// The recorder. One at a time; `Default` is idle and records nothing.
#[derive(Default)]
pub struct Recorder {
    session: Option<Session>,
    last_stop: Option<StopReason>,
    last_files: Vec<RecordedFile>,
}

impl Recorder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_recording(&self) -> bool {
        self.session.is_some()
    }

    pub fn status(&self) -> RecordStatus {
        match &self.session {
            Some(s) => RecordStatus {
                recording: true,
                source: Some(s.config.source),
                elapsed: Duration::from_secs_f64(s.clock as f64 / SAMPLE_RATE as f64),
                files: s.writers.iter().map(WavWriter::snapshot).collect(),
                last_stop: self.last_stop,
            },
            None => RecordStatus {
                recording: false,
                source: None,
                elapsed: Duration::ZERO,
                files: self.last_files.clone(),
                last_stop: self.last_stop,
            },
        }
    }

    /// Start recording. This is the ONLY entry point and it is named for
    /// the explicit panel click that must call it — nothing in the voice
    /// lifecycle may call it. `participants` seeds per-participant files;
    /// late joiners are created on their first frame.
    pub fn start_manual(
        &mut self,
        config: RecordConfig,
        participants: &[Participant],
    ) -> Result<RecordStatus, RecordError> {
        if self.session.is_some() {
            return Err(RecordError::AlreadyRecording);
        }
        let mut writers = Vec::new();
        match config.source {
            RecordSource::Own | RecordSource::Room => {
                let name = if config.source == RecordSource::Own {
                    "Sendiri".to_string()
                } else {
                    "Room".to_string()
                };
                writers.push(WavWriter::create(
                    &config.dir,
                    &file_stem(&config, None),
                    None,
                    name,
                    config.max_file_bytes,
                )?);
            }
            RecordSource::PerParticipant => {
                for p in participants {
                    writers.push(WavWriter::create(
                        &config.dir,
                        &file_stem(&config, Some(p)),
                        Some(p.user_id),
                        p.name.clone(),
                        config.max_file_bytes,
                    )?);
                }
            }
        }
        self.session = Some(Session {
            config,
            writers,
            clock: 0,
        });
        self.last_files.clear();
        Ok(self.status())
    }

    /// Own-mic frame tap. Ignored unless recording the own or room source
    /// (in room mode the coordinator decides whether own mic is in the mix
    /// and feeds `push_room` instead; feeding both would double it).
    pub fn push_own(&mut self, at_sample: u64, samples: &[f32]) -> io::Result<bool> {
        self.push_single(RecordSource::Own, at_sample, samples)
    }

    /// Mixed-room frame tap. Ignored unless recording the room source.
    pub fn push_room(&mut self, at_sample: u64, samples: &[f32]) -> io::Result<bool> {
        self.push_single(RecordSource::Room, at_sample, samples)
    }

    fn push_single(
        &mut self,
        source: RecordSource,
        at_sample: u64,
        samples: &[f32],
    ) -> io::Result<bool> {
        let Some(session) = &mut self.session else {
            return Ok(false);
        };
        if session.config.source != source {
            return Ok(false);
        }
        session.clock = session.clock.max(at_sample + samples.len() as u64);
        match session.writers.first_mut() {
            Some(w) => Ok(w.push_at(at_sample, samples)? > 0 || samples.is_empty()),
            None => Ok(false),
        }
    }

    /// One participant's decoded frame, before mixing — the attribution
    /// tap. In per-participant mode an unknown user gets a file created
    /// on the spot (late joiner), silence-padded to the session clock.
    /// Ignored in own/room mode.
    pub fn push_participant(
        &mut self,
        participant: &Participant,
        at_sample: u64,
        samples: &[f32],
    ) -> io::Result<bool> {
        let Some(session) = &mut self.session else {
            return Ok(false);
        };
        if session.config.source != RecordSource::PerParticipant {
            return Ok(false);
        }
        session.clock = session.clock.max(at_sample + samples.len() as u64);
        if !session
            .writers
            .iter()
            .any(|w| w.user_id == Some(participant.user_id))
        {
            let stem = file_stem(&session.config, Some(participant));
            let writer = WavWriter::create(
                &session.config.dir,
                &stem,
                Some(participant.user_id),
                participant.name.clone(),
                session.config.max_file_bytes,
            )?;
            session.writers.push(writer);
        }
        let writer = session
            .writers
            .iter_mut()
            .find(|w| w.user_id == Some(participant.user_id))
            .expect("just created");
        Ok(writer.push_at(at_sample, samples)? > 0 || samples.is_empty())
    }

    /// Advance the session clock without audio (the coordinator's 20 ms
    /// tick while nobody speaks), so elapsed time and late-joiner padding
    /// stay honest. Files themselves only grow on real frames or padding.
    pub fn advance_clock(&mut self, to_sample: u64) {
        if let Some(session) = &mut self.session {
            session.clock = session.clock.max(to_sample);
        }
    }

    /// Stop and finalise. Idempotent: stopping an idle recorder returns
    /// the last finished files and changes nothing.
    pub fn stop(&mut self, reason: StopReason) -> io::Result<Vec<RecordedFile>> {
        let Some(session) = self.session.take() else {
            return Ok(self.last_files.clone());
        };
        self.last_stop = Some(reason);
        let mut files = Vec::with_capacity(session.writers.len());
        for writer in session.writers {
            files.push(writer.finish()?);
        }
        self.last_files = files.clone();
        Ok(files)
    }

    /// The voice lifecycle hook: leaving or disconnecting always ends a
    /// recording. Safe to call when idle.
    pub fn on_voice_left(&mut self) -> io::Result<Vec<RecordedFile>> {
        self.stop(StopReason::LeftVoice)
    }

    /// One-click delete of finished recordings. Only `.wav` files named
    /// here are removed; a missing file counts as already gone.
    pub fn delete_files(files: &[RecordedFile]) -> io::Result<usize> {
        let mut removed = 0;
        for file in files {
            if file
                .path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("wav"))
            {
                match fs::remove_file(&file.path) {
                    Ok(()) => removed += 1,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(removed)
    }
}

/// Read back a WAV header this module (or any PCM16 mono writer) produced:
/// `(sample_rate, channels, samples)`. Used by tests and import checks.
pub fn wav_info(path: &Path) -> io::Result<(u32, u16, u64)> {
    let bytes = fs::read(path)?;
    let bad = || io::Error::new(io::ErrorKind::InvalidData, "not a PCM WAV file");
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(bad());
    }
    let u16le = |at: usize| u16::from_le_bytes([bytes[at], bytes[at + 1]]);
    let u32le =
        |at: usize| u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
    // Walk chunks to the data chunk; fmt is assumed before it.
    let (mut rate, mut channels, mut bits) = (0u32, 0u16, 0u16);
    let mut at = 12usize;
    loop {
        if at + 8 > bytes.len() {
            return Err(bad());
        }
        let size = u32le(at + 4) as usize;
        match &bytes[at..at + 4] {
            b"fmt " if size >= 16 && at + 8 + 16 <= bytes.len() => {
                channels = u16le(at + 10);
                rate = u32le(at + 12);
                bits = u16le(at + 22);
            }
            b"data" => {
                let frame_bytes = u64::from(channels.max(1)) * u64::from(bits.max(8) / 8);
                return Ok((rate, channels, size as u64 / frame_bytes.max(1)));
            }
            _ => {}
        }
        at += 8 + size + (size % 2);
    }
}

// ---------------------------------------------------------------------------
// The live tap: one process-wide recorder for the one running call, fed by
// the media loop's 20 ms tick (`transport.rs`). Process-wide like the voice
// effects and receive mixer, because there is one call at a time and the
// panel (app), the media loop (transport) and the lifecycle (leave,
// disconnect, plugin off) are three different owners. Starting is still
// manual-only: `start_live_manual` is called from the panel click, never
// from joining or connecting.
// ---------------------------------------------------------------------------

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};

struct Live {
    recorder: Recorder,
    /// Session clock: the next frame's `at_sample`, always a multiple of
    /// [`FRAME_SAMPLES`] (starts at 0, advances one frame per media tick,
    /// silent ticks included).
    clock: u64,
    /// Display names by user id, kept current by the app's roster sync so a
    /// late joiner's file is named for them, not their id.
    names: HashMap<u64, String>,
    /// Why the tap last stopped itself (a disk error), for the panel.
    last_error: Option<String>,
}

static LIVE: OnceLock<Mutex<Live>> = OnceLock::new();
/// Cheap gate for the media tick: false means the tick does no locking.
static LIVE_ON: AtomicBool = AtomicBool::new(false);
/// 0 = not recording, else 1/2/3 for Own/Room/PerParticipant, so the tick
/// knows which taps to feed without locking.
static LIVE_SOURCE: AtomicU8 = AtomicU8::new(0);

fn live() -> MutexGuard<'static, Live> {
    LIVE.get_or_init(|| {
        Mutex::new(Live {
            recorder: Recorder::new(),
            clock: 0,
            names: HashMap::new(),
            last_error: None,
        })
    })
    .lock()
    .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn source_id(source: RecordSource) -> u8 {
    match source {
        RecordSource::Own => 1,
        RecordSource::Room => 2,
        RecordSource::PerParticipant => 3,
    }
}

/// Start the live recording from the panel's explicit click. `participants`
/// seeds per-participant files and the name map (include the local user:
/// their own frame is tapped as a participant in that mode).
pub fn start_live_manual(
    config: RecordConfig,
    participants: &[Participant],
) -> Result<RecordStatus, RecordError> {
    let mut live = live();
    for participant in participants {
        live.names
            .insert(participant.user_id, participant.name.clone());
    }
    let source = config.source;
    let status = live.recorder.start_manual(config, participants)?;
    live.clock = 0;
    live.last_error = None;
    LIVE_SOURCE.store(source_id(source), Ordering::Release);
    LIVE_ON.store(true, Ordering::Release);
    Ok(status)
}

/// Stop the live recording and finalise its files. Idempotent.
pub fn stop_live(reason: StopReason) -> io::Result<Vec<RecordedFile>> {
    let mut live = live();
    LIVE_ON.store(false, Ordering::Release);
    LIVE_SOURCE.store(0, Ordering::Release);
    live.recorder.stop(reason)
}

/// The voice lifecycle hook: leave, disconnect and call error all end the
/// recording. Safe when idle.
pub fn live_on_voice_left() -> io::Result<Vec<RecordedFile>> {
    stop_live(StopReason::LeftVoice)
}

/// What the panel indicator shows, straight from the recorder.
pub fn live_status() -> RecordStatus {
    live().recorder.status()
}

/// Why the tap stopped itself, if it did (cleared on the next start).
pub fn live_last_error() -> Option<String> {
    live().last_error.clone()
}

/// Keep the name map current with the call roster (late joiners).
pub fn set_live_participants(participants: &[Participant]) {
    if participants.is_empty() {
        return;
    }
    let mut live = live();
    for participant in participants {
        live.names
            .insert(participant.user_id, participant.name.clone());
    }
}

/// Which source the live recording captures, if any. Lock-free for the tick.
pub(crate) fn live_source() -> Option<RecordSource> {
    match LIVE_SOURCE.load(Ordering::Acquire) {
        1 => Some(RecordSource::Own),
        2 => Some(RecordSource::Room),
        3 => Some(RecordSource::PerParticipant),
        _ => None,
    }
}

/// This tick's `at_sample`, or `None` when not recording. A multiple of
/// [`FRAME_SAMPLES`] by construction.
pub(crate) fn live_clock() -> Option<u64> {
    if !LIVE_ON.load(Ordering::Acquire) {
        return None;
    }
    let live = live();
    live.recorder.is_recording().then_some(live.clock)
}

/// A tap write failed (disk full, folder gone): finalise what exists and
/// stop, rather than painting "recording" over a dead file. The panel
/// learns through [`live_status`] + [`live_last_error`].
fn tap_failed(live: &mut Live, error: io::Error) {
    log::warn!("voice record: tap write failed, recording stopped: {error}");
    live.last_error = Some(error.to_string());
    LIVE_ON.store(false, Ordering::Release);
    LIVE_SOURCE.store(0, Ordering::Release);
    let _ = live.recorder.stop(StopReason::LeftVoice);
}

/// Own-mic frame tap (after effects/AGC and the send gate, before encode).
pub(crate) fn tap_own(at_sample: u64, frame: &[f32]) {
    if !LIVE_ON.load(Ordering::Acquire) {
        return;
    }
    let mut live = live();
    if let Err(error) = live.recorder.push_own(at_sample, frame) {
        tap_failed(&mut live, error);
    }
}

/// Mixed-room frame tap (what was played, with the local voice mixed in by
/// the caller in room mode).
pub(crate) fn tap_room(at_sample: u64, frame: &[f32]) {
    if !LIVE_ON.load(Ordering::Acquire) {
        return;
    }
    let mut live = live();
    if let Err(error) = live.recorder.push_room(at_sample, frame) {
        tap_failed(&mut live, error);
    }
}

/// One participant's decoded frame, before mix/gain/shaping. Unknown users
/// (joined after the last roster sync) get a file named by id; the roster
/// sync names everyone else.
pub(crate) fn tap_participant(user_id: u64, at_sample: u64, frame: &[f32]) {
    if !LIVE_ON.load(Ordering::Acquire) {
        return;
    }
    let mut live = live();
    let participant = Participant {
        user_id,
        name: live
            .names
            .get(&user_id)
            .cloned()
            .unwrap_or_else(|| format!("user-{user_id}")),
    };
    if let Err(error) = live
        .recorder
        .push_participant(&participant, at_sample, frame)
    {
        tap_failed(&mut live, error);
    }
}

/// End of the media tick: advance the session clock one frame even when
/// nobody spoke, so elapsed time and late-joiner padding stay honest.
pub(crate) fn tap_advance(at_sample: u64) {
    if !LIVE_ON.load(Ordering::Acquire) {
        return;
    }
    let mut live = live();
    let next = at_sample + FRAME_SAMPLES as u64;
    live.clock = live.clock.max(next);
    live.recorder.advance_clock(next);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("rustcord-record-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn config(dir: &Path, source: RecordSource) -> RecordConfig {
        // 2026-12-29 02:03:10 WIB (UTC+7) = 2026-12-28 19:03:10 UTC.
        RecordConfig::new(
            dir.to_path_buf(),
            "Rapat / Mingguan: Q1",
            source,
            1_798_484_590,
            7 * 60,
        )
    }

    fn tone(n: usize, level: f32) -> Vec<f32> {
        (0..n).map(|i| level * (i as f32 * 0.05).sin()).collect()
    }

    #[test]
    fn stamp_and_names_are_local_and_safe() {
        assert_eq!(stamp(1_798_484_590, 7 * 60), "20261229-020310");
        assert_eq!(stamp(0, 0), "19700101-000000");
        assert_eq!(stamp(0, -5 * 60), "19691231-190000");
        assert_eq!(sanitize_name("Rapat / Mingguan: Q1"), "Rapat-Mingguan-Q1");
        assert_eq!(sanitize_name("///"), "voice");
        assert_eq!(sanitize_name("..hidden.."), "hidden");
        let dir = temp_dir("names");
        let cfg = config(&dir, RecordSource::Room);
        assert_eq!(
            file_stem(&cfg, None),
            "rapat-Rapat-Mingguan-Q1-room-20261229-020310"
        );
        let p = Participant {
            user_id: 7,
            name: "Riko (HP)".into(),
        };
        let cfg = config(&dir, RecordSource::PerParticipant);
        assert_eq!(
            file_stem(&cfg, Some(&p)),
            "rapat-Rapat-Mingguan-Q1-peserta-Riko-HP-20261229-020310"
        );
    }

    #[test]
    fn room_wav_header_duration_and_samples_are_right() {
        let dir = temp_dir("room");
        let mut rec = Recorder::new();
        assert!(!rec.status().recording);
        // Frames before a manual start go nowhere: no silent recording.
        assert!(!rec.push_room(0, &tone(FRAME_SAMPLES, 0.5)).unwrap());
        let status = rec
            .start_manual(config(&dir, RecordSource::Room), &[])
            .unwrap();
        assert!(status.recording && status.source == Some(RecordSource::Room));
        assert!(matches!(
            rec.start_manual(config(&dir, RecordSource::Own), &[]),
            Err(RecordError::AlreadyRecording)
        ));
        // Two seconds in 20 ms frames.
        for i in 0..100u64 {
            assert!(
                rec.push_room(i * FRAME_SAMPLES as u64, &tone(FRAME_SAMPLES, 0.5))
                    .unwrap()
            );
        }
        assert_eq!(rec.status().elapsed, Duration::from_secs(2));
        let files = rec.stop(StopReason::Manual).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].duration(), Duration::from_secs(2));
        assert!(
            files[0]
                .path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .ends_with("-room-20261229-020310.wav")
        );
        let (rate, channels, samples) = wav_info(&files[0].path).unwrap();
        assert_eq!((rate, channels, samples), (48_000, 1, 96_000));
        let bytes = fs::read(&files[0].path).unwrap();
        assert_eq!(bytes.len(), 44 + 96_000 * 2);
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(
            u32::from_le_bytes(bytes[4..8].try_into().unwrap()),
            36 + 96_000 * 2
        );
        assert_eq!(
            u32::from_le_bytes(bytes[40..44].try_into().unwrap()),
            96_000 * 2
        );
        assert!(!rec.status().recording);
        assert_eq!(rec.status().last_stop, Some(StopReason::Manual));
    }

    #[test]
    fn own_source_ignores_room_and_participant_frames() {
        let dir = temp_dir("own");
        let mut rec = Recorder::new();
        rec.start_manual(config(&dir, RecordSource::Own), &[])
            .unwrap();
        assert!(rec.push_own(0, &tone(FRAME_SAMPLES, 0.25)).unwrap());
        assert!(
            !rec.push_room(FRAME_SAMPLES as u64, &tone(FRAME_SAMPLES, 0.9))
                .unwrap()
        );
        let p = Participant {
            user_id: 1,
            name: "Riko".into(),
        };
        assert!(
            !rec.push_participant(&p, FRAME_SAMPLES as u64, &tone(FRAME_SAMPLES, 0.9))
                .unwrap()
        );
        let files = rec.stop(StopReason::Manual).unwrap();
        assert_eq!(files[0].samples, FRAME_SAMPLES as u64);
    }

    #[test]
    fn per_participant_files_pad_silence_and_late_joiners_align() {
        let dir = temp_dir("per");
        let raka = Participant {
            user_id: 1,
            name: "Raka".into(),
        };
        let riko = Participant {
            user_id: 2,
            name: "Riko".into(),
        };
        let mut rec = Recorder::new();
        rec.start_manual(config(&dir, RecordSource::PerParticipant), &[raka.clone()])
            .unwrap();
        // Raka speaks at 0, Riko joins and first speaks at 1 s.
        rec.push_participant(&raka, 0, &tone(FRAME_SAMPLES, 0.5))
            .unwrap();
        rec.advance_clock(48_000);
        rec.push_participant(&riko, 48_000, &tone(FRAME_SAMPLES, 0.5))
            .unwrap();
        // A replayed old frame is trimmed, not duplicated.
        rec.push_participant(&raka, 0, &tone(FRAME_SAMPLES, 0.5))
            .unwrap();
        let files = rec.on_voice_left().unwrap();
        assert_eq!(files.len(), 2);
        let raka_file = files.iter().find(|f| f.user_id == Some(1)).unwrap();
        let riko_file = files.iter().find(|f| f.user_id == Some(2)).unwrap();
        assert_eq!(raka_file.samples, FRAME_SAMPLES as u64);
        assert_eq!(riko_file.samples, 48_000 + FRAME_SAMPLES as u64);
        // Riko's first second is silence.
        let bytes = fs::read(&riko_file.path).unwrap();
        assert!(bytes[44..44 + 96_000].iter().all(|b| *b == 0));
        assert_eq!(rec.status().last_stop, Some(StopReason::LeftVoice));
        // Leaving again is a safe no-op returning the same files.
        assert_eq!(rec.on_voice_left().unwrap(), files);
    }

    #[test]
    fn collisions_never_overwrite_and_delete_removes() {
        let dir = temp_dir("collide");
        let mut rec = Recorder::new();
        rec.start_manual(config(&dir, RecordSource::Room), &[])
            .unwrap();
        rec.push_room(0, &tone(FRAME_SAMPLES, 0.5)).unwrap();
        let first = rec.stop(StopReason::Manual).unwrap();
        rec.start_manual(config(&dir, RecordSource::Room), &[])
            .unwrap();
        rec.push_room(0, &tone(FRAME_SAMPLES, 0.5)).unwrap();
        let second = rec.stop(StopReason::Manual).unwrap();
        assert_ne!(first[0].path, second[0].path);
        assert!(
            second[0]
                .path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .contains("-2.wav")
        );
        assert!(first[0].path.exists() && second[0].path.exists());
        assert_eq!(
            Recorder::delete_files(&[first[0].clone(), second[0].clone()]).unwrap(),
            2
        );
        assert!(!first[0].path.exists() && !second[0].path.exists());
        // Deleting again: already gone, not an error.
        assert_eq!(Recorder::delete_files(&first).unwrap(), 0);
    }

    #[test]
    fn size_ceiling_truncates_instead_of_corrupting() {
        let dir = temp_dir("cap");
        let mut cfg = config(&dir, RecordSource::Room);
        cfg.max_file_bytes = 44 + 2_000; // 1000 samples
        let mut rec = Recorder::new();
        rec.start_manual(cfg, &[]).unwrap();
        rec.push_room(0, &tone(5_000, 0.5)).unwrap();
        let files = rec.stop(StopReason::Manual).unwrap();
        assert_eq!(files[0].samples, 1_000);
        assert!(files[0].truncated);
        assert_eq!(wav_info(&files[0].path).unwrap().2, 1_000);
    }

    /// CPU measure, run on demand:
    /// `cargo test -p voice record::tests::cpu -- --ignored --nocapture`
    /// (once `pub mod record;` is wired in lib.rs).
    #[test]
    #[ignore]
    fn cpu_one_minute_room_and_eight_participants() {
        let dir = temp_dir("cpu");
        let frame = tone(FRAME_SAMPLES, 0.5);
        let started = std::time::Instant::now();
        let mut rec = Recorder::new();
        rec.start_manual(config(&dir, RecordSource::Room), &[])
            .unwrap();
        for i in 0..3_000u64 {
            rec.push_room(i * FRAME_SAMPLES as u64, &frame).unwrap();
        }
        rec.stop(StopReason::Manual).unwrap();
        println!("room 60s audio: {:?}", started.elapsed());

        let people: Vec<Participant> = (0..8)
            .map(|i| Participant {
                user_id: i,
                name: format!("P{i}"),
            })
            .collect();
        let started = std::time::Instant::now();
        rec.start_manual(config(&dir, RecordSource::PerParticipant), &people)
            .unwrap();
        for i in 0..3_000u64 {
            for p in &people {
                rec.push_participant(p, i * FRAME_SAMPLES as u64, &frame)
                    .unwrap();
            }
        }
        rec.stop(StopReason::Manual).unwrap();
        println!("8 participants x 60s audio: {:?}", started.elapsed());
    }

    #[test]
    fn live_tap_clock_advances_on_silent_ticks_and_stops_on_leave() {
        // The live recorder is process-wide; this is its only test.
        let dir = temp_dir("live");
        let people = vec![
            Participant {
                user_id: 1,
                name: "Raka".into(),
            },
            Participant {
                user_id: 2,
                name: "Riko".into(),
            },
        ];
        assert_eq!(live_clock(), None, "idle tap has no clock");
        let status =
            start_live_manual(config(&dir, RecordSource::PerParticipant), &people).unwrap();
        assert!(status.recording);
        assert_eq!(live_source(), Some(RecordSource::PerParticipant));
        let frame = tone(FRAME_SAMPLES, 0.5);
        // Tick 0: Riko speaks. Ticks 1-2: silence, clock still advances.
        // Tick 3: Raka (own frame tapped as a participant) speaks, padded.
        for tick in 0..4u64 {
            let at = live_clock().unwrap();
            assert_eq!(at, tick * FRAME_SAMPLES as u64);
            assert_eq!(at % FRAME_SAMPLES as u64, 0);
            match tick {
                0 => tap_participant(2, at, &frame),
                3 => tap_participant(1, at, &frame),
                _ => {}
            }
            tap_advance(at);
        }
        assert_eq!(live_status().elapsed, Duration::from_millis(80));
        let files = live_on_voice_left().unwrap();
        assert_eq!(live_clock(), None);
        assert_eq!(live_source(), None);
        assert!(!live_status().recording);
        let raka = files.iter().find(|f| f.user_id == Some(1)).unwrap();
        assert_eq!(
            raka.samples,
            4 * FRAME_SAMPLES as u64,
            "silence padded to the session clock"
        );
        // Idempotent: a second leave returns the same finished files.
        assert_eq!(live_on_voice_left().unwrap().len(), files.len());
    }
}
