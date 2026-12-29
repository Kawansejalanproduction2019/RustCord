//! The voice panel's record + meeting-transcript section.
//!
//! Honesty rules this panel keeps:
//! - The red indicator lights only when the coordinator confirms a
//!   recording is actually running ([`RecordPanel::confirm_recording`]);
//!   clicking Start alone never paints "recording".
//! - The transcript engine line always shows the real engine status. With
//!   no local engine it says so and why (see the STT gate in
//!   `rencord::plugins::meeting_transcript`); it never implies live
//!   transcription is happening.
//! - Nothing here starts by itself. Every action is a value returned to
//!   the coordinator from an explicit click; leaving voice is the
//!   coordinator's stop path, mirrored here by
//!   [`RecordPanel::on_voice_left`].
//!
//! The coordinator owns the recorder (voice crate `record.rs`), the
//! transcript session and the files; this module owns the choices, the
//! indicator state and the drawing. See docs/fork11-record-transcript.md
//! for the exact wiring.

use super::button::{Button, Look, Size};
use crate::style::{medium, Theme};
use eframe::egui::{self, vec2, Color32, RichText, ScrollArea, Sense, Ui};
use rencord::plugins::meeting_transcript::{
    timestamp, CallRecap, EngineStatus, KeywordAlert, Mark, Participant, ParticipantFilter,
    Segment, SpeakerTimeline, Summary, NO_ENGINE_MESSAGE,
};
use rencord::plugins::whisper_install::{ArtifactId, InstallState, Progress};
use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Duration;

/// Which stream to record. Mirrors `voice::record::RecordSource`; kept
/// separate so the panel compiles before the coordinator wires the voice
/// crate's module in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SourceChoice {
    Own,
    #[default]
    Room,
    PerParticipant,
}

impl SourceChoice {
    pub fn label(self) -> &'static str {
        match self {
            SourceChoice::Own => "Own microphone",
            SourceChoice::Room => "Room",
            SourceChoice::PerParticipant => "Separate per participant",
        }
    }
}

/// One participant row: who they are and whether their stream is noted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PanelParticipant {
    pub user_id: u64,
    pub name: String,
    pub noted: bool,
}

/// A confirmed, running recording, as the coordinator reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordingView {
    pub source: SourceChoice,
    pub elapsed: Duration,
    pub file_names: Vec<String>,
}

/// What a click asked the coordinator to do. The panel never does these
/// itself, so it cannot fake a state the backend did not reach.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PanelAction {
    StartRecording {
        source: SourceChoice,
    },
    StopRecording,
    StartTranscript {
        filter: ParticipantFilter,
        keywords: Vec<String>,
    },
    StopTranscript,
    /// Import this recording file and transcribe it locally, noting it
    /// under `speaker` (certain attribution for a per-participant file).
    ImportFile {
        path: PathBuf,
        speaker: Participant,
    },
    /// One click: delete the recordings and the notes.
    DeleteAll,
    /// Save the notes as markdown next to the recordings.
    SaveNotes,
    /// The user confirmed the full consent text: download and install
    /// the local transcription engine. Only ever emitted from the
    /// confirm click, never from the first Install click.
    InstallEngine,
    /// Cancel the engine install in flight.
    CancelInstall,
}

#[derive(Clone, Debug)]
pub struct RecordPanel {
    pub source: SourceChoice,
    /// `Some` only while the coordinator confirms recording is running.
    pub recording: Option<RecordingView>,
    /// A start was clicked but not yet confirmed; the indicator stays off.
    pub start_pending: bool,
    pub transcript_on: bool,
    pub engine: EngineStatus,
    pub participants: Vec<PanelParticipant>,
    /// Comma-separated keyword alerts, as typed.
    pub keywords: String,
    pub import_path: String,
    /// Who an imported file is noted under (index into `participants`).
    pub import_speaker: usize,
    pub segments: Vec<Segment>,
    pub alerts: Vec<KeywordAlert>,
    pub summary: Summary,
    /// Per-speaker timeline and whole-call recap, from the session.
    pub timeline: Vec<SpeakerTimeline>,
    pub recap: CallRecap,
    /// Transcript search text; filters the displayed segments only.
    pub search: String,
    /// Engine install progress from the coordinator, while installing
    /// and after it finishes or fails (so the outcome stays visible).
    pub install_progress: Option<Progress>,
    /// Full consent text for the in-app engine install, built by the
    /// coordinator from the install plan. Shown before any download.
    pub install_consent_text: String,
    /// Folder the engine installs into, for the summary line.
    pub install_dir: String,
    /// First Install click happened; the full consent text is showing
    /// and nothing has downloaded yet.
    pub consent_pending: bool,
    /// Record & transcribe was chosen: when this recording stops, the
    /// per-participant files are transcribed without another click.
    pub auto_transcribe: bool,
    /// Last thing that happened, in plain words ("Saved 2 files", an error).
    pub status_line: String,
    /// Finished recording files, for display and delete.
    pub finished_files: Vec<String>,
}

impl Default for RecordPanel {
    fn default() -> Self {
        Self {
            source: SourceChoice::default(),
            recording: None,
            start_pending: false,
            transcript_on: false,
            engine: EngineStatus::Unavailable {
                reason: NO_ENGINE_MESSAGE.to_string(),
            },
            participants: Vec::new(),
            keywords: String::new(),
            import_path: String::new(),
            import_speaker: 0,
            segments: Vec::new(),
            alerts: Vec::new(),
            summary: Summary::default(),
            timeline: Vec::new(),
            recap: CallRecap::default(),
            search: String::new(),
            install_progress: None,
            install_consent_text: String::new(),
            install_dir: String::new(),
            consent_pending: false,
            auto_transcribe: false,
            status_line: String::new(),
            finished_files: Vec::new(),
        }
    }
}

impl RecordPanel {
    /// The indicator truth: lit only on a confirmed recording.
    pub fn indicator_lit(&self) -> bool {
        self.recording.is_some()
    }

    pub fn filter(&self) -> ParticipantFilter {
        if self.participants.iter().all(|p| p.noted) {
            ParticipantFilter::All
        } else {
            ParticipantFilter::Only(
                self.participants
                    .iter()
                    .filter(|p| p.noted)
                    .map(|p| p.user_id)
                    .collect::<HashSet<_>>(),
            )
        }
    }

    pub fn keyword_list(&self) -> Vec<String> {
        self.keywords
            .split(',')
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
            .collect()
    }

    /// Start clicked. Returns the action; the indicator does NOT light
    /// until [`Self::confirm_recording`].
    pub fn press_start_recording(&mut self) -> Option<PanelAction> {
        if self.recording.is_some() || self.start_pending {
            return None;
        }
        self.start_pending = true;
        Some(PanelAction::StartRecording {
            source: self.source,
        })
    }

    /// The coordinator's recorder is really running now.
    pub fn confirm_recording(&mut self, view: RecordingView) {
        self.start_pending = false;
        self.recording = Some(view);
    }

    /// A start failed; say why, indicator stays dark.
    pub fn recording_failed(&mut self, reason: String) {
        self.start_pending = false;
        self.recording = None;
        self.auto_transcribe = false;
        self.status_line = reason;
    }

    /// One click: record one file per participant with noting on, and
    /// transcribe those files as soon as the recording stops. Refuses
    /// honestly when there is no engine to transcribe with.
    pub fn press_record_and_transcribe(&mut self) -> Vec<PanelAction> {
        if self.recording.is_some() || self.start_pending {
            return Vec::new();
        }
        if let EngineStatus::Unavailable { reason } = &self.engine {
            self.status_line = reason.clone();
            return Vec::new();
        }
        self.source = SourceChoice::PerParticipant;
        self.auto_transcribe = true;
        let mut actions = Vec::new();
        if !self.transcript_on {
            self.transcript_on = true;
            actions.push(PanelAction::StartTranscript {
                filter: self.filter(),
                keywords: self.keyword_list(),
            });
        }
        if let Some(action) = self.press_start_recording() {
            actions.push(action);
        }
        actions
    }

    /// The stop button says what stopping will do.
    pub fn stop_label(&self) -> &'static str {
        if self.auto_transcribe {
            "Stop & transcribe"
        } else {
            "Stop recording"
        }
    }

    /// First Install click: show the full consent text. Downloads
    /// nothing and returns no action.
    pub fn press_install_request(&mut self) {
        if !self.install_busy() {
            self.consent_pending = true;
        }
    }

    /// Confirm click on the consent text: the only path that asks the
    /// coordinator to download.
    pub fn press_install_confirm(&mut self) -> Option<PanelAction> {
        if !self.consent_pending || self.install_busy() {
            return None;
        }
        self.consent_pending = false;
        Some(PanelAction::InstallEngine)
    }

    pub fn press_install_batal(&mut self) {
        self.consent_pending = false;
    }

    /// An install is actually running (not done, failed or cancelled).
    pub fn install_busy(&self) -> bool {
        matches!(
            self.install_progress.as_ref().map(|p| &p.state),
            Some(
                InstallState::AwaitingConsent
                    | InstallState::Downloading { .. }
                    | InstallState::Verifying { .. }
                    | InstallState::Extracting
                    | InstallState::Installing
            )
        )
    }

    /// Segments the search field lets through: a plain case-insensitive
    /// contains on the text or the speaker name, for display only. (The
    /// core's word-ish `Session::search` backs the saved markdown.)
    pub fn visible_segments(&self) -> Vec<&Segment> {
        let query = self.search.trim().to_lowercase();
        if query.is_empty() {
            return self.segments.iter().collect();
        }
        self.segments
            .iter()
            .filter(|segment| {
                segment.text.to_lowercase().contains(&query)
                    || segment.name.to_lowercase().contains(&query)
            })
            .collect()
    }

    pub fn press_stop_recording(&mut self) -> Option<PanelAction> {
        if self.recording.is_none() && !self.start_pending {
            return None;
        }
        Some(PanelAction::StopRecording)
    }

    /// Recording ended (manual, left voice, plugin off): indicator out,
    /// finished files shown.
    pub fn recording_stopped(&mut self, finished_files: Vec<String>, note: String) {
        self.recording = None;
        self.start_pending = false;
        self.finished_files = finished_files;
        self.status_line = note;
    }

    pub fn press_toggle_transcript(&mut self) -> PanelAction {
        if self.transcript_on {
            self.transcript_on = false;
            PanelAction::StopTranscript
        } else {
            self.transcript_on = true;
            PanelAction::StartTranscript {
                filter: self.filter(),
                keywords: self.keyword_list(),
            }
        }
    }

    pub fn press_import(&mut self) -> Option<PanelAction> {
        let path = self.import_path.trim();
        if path.is_empty() {
            self.status_line = "Isi path file rekaman dulu.".to_string();
            return None;
        }
        if matches!(self.engine, EngineStatus::Unavailable { .. }) {
            // Honest refusal in the panel, before any fake progress.
            self.status_line = NO_ENGINE_MESSAGE.to_string();
            return None;
        }
        let speaker = self.participants.get(self.import_speaker)?;
        Some(PanelAction::ImportFile {
            path: PathBuf::from(path),
            speaker: Participant {
                user_id: speaker.user_id,
                name: speaker.name.clone(),
            },
        })
    }

    /// One click deletes recordings + notes (coordinator does the files;
    /// the panel clears its view immediately).
    pub fn press_delete_all(&mut self) -> PanelAction {
        self.segments.clear();
        self.alerts.clear();
        self.summary = Summary::default();
        self.timeline.clear();
        self.recap = CallRecap::default();
        self.search.clear();
        self.auto_transcribe = false;
        self.finished_files.clear();
        // The installed engine is not recordings or notes; it stays.
        self.status_line =
            "Rekaman dan catatan dihapus. Engine transkrip lokal tetap terpasang.".to_string();
        PanelAction::DeleteAll
    }

    /// Leaving voice: indicator out, noting off. Notes stay until deleted.
    pub fn on_voice_left(&mut self) {
        self.recording = None;
        self.start_pending = false;
        self.transcript_on = false;
    }
}

fn clock(elapsed: Duration) -> String {
    let secs = elapsed.as_secs();
    format!(
        "{:02}:{:02}:{:02}",
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60
    )
}

/// Draw the section; returns the actions clicks asked for.
pub fn record_panel(ui: &mut Ui, t: &Theme, panel: &mut RecordPanel) -> Vec<PanelAction> {
    let mut actions = Vec::new();
    let tr = crate::i18n::tr;

    ui.label(
        RichText::new(tr("Record & meeting notes"))
            .font(medium(14.0))
            .color(t.header_primary),
    );
    ui.add_space(4.0);

    // Indicator: a drawn dot (no emoji), red only while confirmed.
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(vec2(12.0, 12.0), Sense::hover());
        let lit = panel.indicator_lit();
        let colour = if lit {
            Color32::from_rgb(0xED, 0x42, 0x45)
        } else {
            t.text_muted
        };
        ui.painter().circle_filled(rect.center(), 5.0, colour);
        if lit {
            ui.painter()
                .circle_stroke(rect.center(), 8.0, egui::Stroke::new(1.5_f32, colour));
        }
        let text = match &panel.recording {
            Some(view) => format!(
                "{} {} — {}",
                tr("Recording"),
                clock(view.elapsed),
                tr(view.source.label())
            ),
            None if panel.start_pending => tr("Starting recording…").to_string(),
            None => tr("Not recording").to_string(),
        };
        ui.label(RichText::new(text).font(medium(13.0)).color(if lit {
            t.header_primary
        } else {
            t.text_muted
        }));
    });
    ui.label(
        RichText::new(tr("Recording starts only from this button, stops when you leave voice, and stays on this PC."))
            .font(medium(12.0))
            .color(t.text_muted),
    );
    ui.add_space(6.0);

    // Source choice, locked while recording.
    ui.add_enabled_ui(panel.recording.is_none() && !panel.start_pending, |ui| {
        for choice in [
            SourceChoice::Own,
            SourceChoice::Room,
            SourceChoice::PerParticipant,
        ] {
            ui.radio_value(&mut panel.source, choice, tr(choice.label()));
        }
    });
    if panel.source == SourceChoice::PerParticipant {
        ui.label(
            RichText::new(tr("One WAV per participant, about 345 MB per hour each."))
                .font(medium(12.0))
                .color(t.text_muted),
        );
    }
    ui.add_space(6.0);

    ui.horizontal(|ui| {
        if panel.recording.is_some() || panel.start_pending {
            if Button::new(Look::Critical, tr(panel.stop_label()))
                .size(Size::Sm)
                .show(ui, t)
                .clicked()
            {
                if let Some(action) = panel.press_stop_recording() {
                    actions.push(action);
                }
            }
        } else if Button::new(Look::Primary, tr("Start recording"))
            .size(Size::Sm)
            .show(ui, t)
            .clicked()
        {
            if let Some(action) = panel.press_start_recording() {
                actions.push(action);
            }
        }
        let transcript_label = if panel.transcript_on {
            tr("Stop noting")
        } else {
            tr("Start noting")
        };
        if Button::new(Look::Secondary, transcript_label)
            .size(Size::Sm)
            .show(ui, t)
            .clicked()
        {
            actions.push(panel.press_toggle_transcript());
        }
    });
    if panel.recording.is_none() && !panel.start_pending {
        ui.add_space(4.0);
        let ready = matches!(panel.engine, EngineStatus::Ready { .. });
        if Button::new(Look::Primary, tr("Record & transcribe"))
            .size(Size::Sm)
            .enabled(ready)
            .show(ui, t)
            .clicked()
        {
            actions.extend(panel.press_record_and_transcribe());
        }
        ui.label(
            RichText::new(tr(
                "Separate file per participant, noting on; stopping transcribes them locally.",
            ))
            .font(medium(12.0))
            .color(t.text_muted),
        );
    } else if panel.auto_transcribe {
        ui.label(
            RichText::new(tr(
                "Stopping will transcribe each participant file locally.",
            ))
            .font(medium(12.0))
            .color(t.text_muted),
        );
    }
    ui.add_space(6.0);

    // Engine truth, always visible.
    match &panel.engine {
        EngineStatus::Ready { name } => {
            ui.label(
                RichText::new(format!("{}: {name}", tr("Local transcription engine")))
                    .font(medium(12.0))
                    .color(t.text_muted),
            );
        }
        EngineStatus::Unavailable { reason } => {
            ui.label(
                RichText::new(reason.clone())
                    .font(medium(12.0))
                    .color(t.text_muted),
            );
        }
    }
    install_section(ui, t, panel, &mut actions);
    ui.add_space(6.0);

    // Who gets noted.
    if !panel.participants.is_empty() {
        ui.label(
            RichText::new(tr("Note these participants"))
                .font(medium(13.0))
                .color(t.header_primary),
        );
        for participant in &mut panel.participants {
            ui.checkbox(&mut participant.noted, participant.name.clone());
        }
        ui.add_space(4.0);
    }

    ui.label(
        RichText::new(tr("Keyword alerts (comma separated)"))
            .font(medium(12.0))
            .color(t.text_muted),
    );
    ui.add(
        egui::TextEdit::singleline(&mut panel.keywords)
            .hint_text("deadline, deploy")
            .desired_width(f32::INFINITY),
    );
    ui.add_space(6.0);

    // Import a recording file for local transcription.
    ui.label(
        RichText::new(tr("Transcribe a recording file (local)"))
            .font(medium(13.0))
            .color(t.header_primary),
    );
    ui.add(
        egui::TextEdit::singleline(&mut panel.import_path)
            .hint_text("C:\\…\\rapat-….wav")
            .desired_width(f32::INFINITY),
    );
    if !panel.participants.is_empty() {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(tr("Speaker"))
                    .font(medium(12.0))
                    .color(t.text_muted),
            );
            for (index, participant) in panel.participants.iter().enumerate() {
                ui.radio_value(&mut panel.import_speaker, index, participant.name.clone());
            }
        });
    }
    ui.horizontal(|ui| {
        let ready = matches!(panel.engine, EngineStatus::Ready { .. });
        if Button::new(Look::Secondary, tr("Import & transcribe"))
            .size(Size::Sm)
            .enabled(ready)
            .show(ui, t)
            .clicked()
        {
            if let Some(action) = panel.press_import() {
                actions.push(action);
            }
        }
        if Button::new(Look::Secondary, tr("Save notes"))
            .size(Size::Sm)
            .enabled(!panel.segments.is_empty())
            .show(ui, t)
            .clicked()
        {
            actions.push(PanelAction::SaveNotes);
        }
        if Button::new(Look::CriticalSecondary, tr("Delete recordings & notes"))
            .size(Size::Sm)
            .enabled(!panel.segments.is_empty() || !panel.finished_files.is_empty())
            .show(ui, t)
            .clicked()
        {
            actions.push(panel.press_delete_all());
        }
    });

    if !panel.status_line.is_empty() {
        ui.add_space(4.0);
        ui.label(
            RichText::new(panel.status_line.clone())
                .font(medium(12.0))
                .color(t.text_muted),
        );
    }
    for name in &panel.finished_files {
        ui.label(
            RichText::new(name.clone())
                .font(medium(12.0))
                .color(t.text_muted),
        );
    }

    // Alerts first: the name-mention is the point.
    if let Some(alert) = panel.alerts.last() {
        ui.add_space(6.0);
        ui.label(
            RichText::new(format!(
                "{} {} — {}: {}",
                tr("Mentioned"),
                alert.keyword,
                alert.name,
                alert.text
            ))
            .font(medium(13.0))
            .color(t.header_primary),
        );
    }

    // Machine-marked summary.
    if !panel.summary.decisions.is_empty()
        || !panel.summary.tasks.is_empty()
        || !panel.summary.questions.is_empty()
    {
        ui.add_space(6.0);
        ui.label(
            RichText::new(tr("Summary (machine-marked, check it)"))
                .font(medium(13.0))
                .color(t.header_primary),
        );
        for segment in &panel.summary.decisions {
            ui.label(
                RichText::new(format!(
                    "{} {} {}: {}",
                    tr("Decision"),
                    timestamp(segment.start),
                    segment.name,
                    segment.text
                ))
                .font(medium(12.0))
                .color(t.text_normal),
            );
        }
        for segment in &panel.summary.questions {
            ui.label(
                RichText::new(format!(
                    "{} {} {}: {}",
                    tr("Question"),
                    timestamp(segment.start),
                    segment.name,
                    segment.text
                ))
                .font(medium(12.0))
                .color(t.text_normal),
            );
        }
        for segment in &panel.summary.tasks {
            let assignee = segment.marks.iter().find_map(|m| match m {
                Mark::Task { assignee } => assignee.clone(),
                _ => None,
            });
            let who = assignee
                .map(|name| format!(" ({name})"))
                .unwrap_or_default();
            ui.label(
                RichText::new(format!(
                    "{} {} {}{}: {}",
                    tr("Task"),
                    timestamp(segment.start),
                    segment.name,
                    who,
                    segment.text
                ))
                .font(medium(12.0))
                .color(t.text_normal),
            );
        }
    }

    // Whole-call recap and per-speaker timeline, from the session.
    if panel.recap.segment_count > 0 {
        ui.add_space(6.0);
        let recap = &panel.recap;
        let keywords = if recap.top_keywords.is_empty() {
            String::new()
        } else {
            format!(
                " {}: {}",
                tr("Top keywords"),
                recap
                    .top_keywords
                    .iter()
                    .map(|(word, count)| format!("{word} ({count}x)"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        ui.label(
            RichText::new(format!(
                "{} {:.0}s, {} {}, {} {:.0}s, {} {:.0}s, {} {}, {} {}, {} {}, {} {}.{}",
                tr("Recap: duration"),
                recap.duration_seconds,
                recap.participant_count,
                tr("participants"),
                tr("total talk"),
                recap.total_talk_seconds,
                tr("overlap"),
                recap.overlap_seconds,
                recap.silence_gaps.len(),
                tr("long silence gaps"),
                recap.decision_count,
                tr("decisions"),
                recap.task_count,
                tr("tasks"),
                recap.question_count,
                tr("questions"),
                keywords,
            ))
            .font(medium(12.0))
            .color(t.text_muted),
        );
        for row in &panel.timeline {
            ui.label(
                RichText::new(format!(
                    "{}: {:.0}s ({:.1}%), {} {}, {} {:.0}s, {} {:.0}s",
                    row.name,
                    row.talk_seconds,
                    row.talk_share * 100.0,
                    row.turn_count,
                    tr("turns"),
                    tr("longest"),
                    row.longest_turn_seconds,
                    tr("overlap"),
                    row.overlap_seconds,
                ))
                .font(medium(12.0))
                .color(t.text_normal),
            );
        }
    }

    // The transcript itself, filtered by the search field.
    if !panel.segments.is_empty() {
        ui.add_space(6.0);
        ui.add(
            egui::TextEdit::singleline(&mut panel.search)
                .hint_text(tr("Search transcript"))
                .desired_width(f32::INFINITY),
        );
        let visible = panel.visible_segments();
        if !panel.search.trim().is_empty() {
            ui.label(
                RichText::new(format!(
                    "{} {} {} {}",
                    visible.len(),
                    tr("of"),
                    panel.segments.len(),
                    tr("segments match")
                ))
                .font(medium(12.0))
                .color(t.text_muted),
            );
        }
        ScrollArea::vertical()
            .id_salt("record_panel_transcript")
            .max_height(220.0)
            .stick_to_bottom(panel.search.trim().is_empty())
            .show(ui, |ui| {
                for segment in visible {
                    ui.label(
                        RichText::new(format!(
                            "{} {}: {}",
                            timestamp(segment.start),
                            segment.name,
                            segment.text
                        ))
                        .font(medium(13.0))
                        .color(t.text_normal),
                    );
                }
            });
    }

    actions
}

fn install_state_label(state: &InstallState) -> String {
    match state {
        InstallState::AwaitingConsent => "Menyiapkan unduhan".to_string(),
        InstallState::Downloading { artifact } => match artifact {
            ArtifactId::BinaryZip => "Mengunduh whisper.cpp".to_string(),
            ArtifactId::Model => "Mengunduh model Whisper small q5_1".to_string(),
        },
        InstallState::Verifying { artifact } => match artifact {
            ArtifactId::BinaryZip => "Memverifikasi whisper.cpp (SHA-256)".to_string(),
            ArtifactId::Model => "Memverifikasi model (SHA-256)".to_string(),
        },
        InstallState::Extracting => "Mengekstrak whisper.cpp".to_string(),
        InstallState::Installing => "Memasang engine".to_string(),
        InstallState::Done => "Engine terpasang".to_string(),
        InstallState::Cancelled => "Install dibatalkan".to_string(),
        InstallState::Failed { reason } => format!("Install gagal: {reason}"),
    }
}

/// The opt-in engine install: summary, then the full consent text, then
/// progress. Two clicks before anything downloads; the confirm click is
/// the only one that emits [`PanelAction::InstallEngine`].
fn install_section(
    ui: &mut Ui,
    t: &Theme,
    panel: &mut RecordPanel,
    actions: &mut Vec<PanelAction>,
) {
    let tr = crate::i18n::tr;
    let unavailable = matches!(panel.engine, EngineStatus::Unavailable { .. });
    if !unavailable && panel.install_progress.is_none() && !panel.consent_pending {
        return;
    }
    ui.add_space(4.0);
    if panel.consent_pending {
        // Step two: the full consent text, exactly as the coordinator
        // built it from the plan (size, sources, license, folder).
        let text = if panel.install_consent_text.is_empty() {
            format!(
                "Unduh engine transkrip lokal 199 MB (199253915 bytes) dari GitHub whisper.cpp dan Hugging Face, lisensi MIT, ke folder {}. Belum ada yang diunduh.",
                panel.install_dir
            )
        } else {
            panel.install_consent_text.clone()
        };
        ui.label(RichText::new(text).font(medium(12.0)).color(t.text_normal));
        ui.horizontal(|ui| {
            if Button::new(Look::Primary, tr("Confirm download"))
                .size(Size::Sm)
                .show(ui, t)
                .clicked()
            {
                if let Some(action) = panel.press_install_confirm() {
                    actions.push(action);
                }
            }
            if Button::new(Look::Secondary, tr("Batal"))
                .size(Size::Sm)
                .show(ui, t)
                .clicked()
            {
                panel.press_install_batal();
            }
        });
        return;
    }
    if let Some(progress) = &panel.install_progress {
        let percent = progress.fraction() * 100.0;
        ui.add(
            egui::ProgressBar::new(progress.fraction() as f32)
                .fill(t.accent)
                .desired_height(6.0),
        );
        ui.label(
            RichText::new(format!(
                "{} — {:.0}% ({:.1} / {:.1} MB)",
                install_state_label(&progress.state),
                percent,
                progress.downloaded as f64 / 1_000_000.0,
                progress.total as f64 / 1_000_000.0,
            ))
            .font(medium(12.0))
            .color(t.text_muted),
        );
        if panel.install_busy()
            && Button::new(Look::Secondary, tr("Cancel install"))
                .size(Size::Sm)
                .show(ui, t)
                .clicked()
        {
            actions.push(PanelAction::CancelInstall);
        }
        if !panel.install_busy() && unavailable {
            // Failed or cancelled: the summary and Install button below
            // are the retry path, next to the honest error above.
        } else {
            return;
        }
    }
    if unavailable {
        ui.label(
            RichText::new(format!(
                "{} 199 MB (199253915 bytes): whisper.cpp dari GitHub + model Whisper small q5_1 dari Hugging Face, lisensi MIT, dipasang ke {}. {}",
                tr("Optional local engine download:"),
                panel.install_dir,
                tr("Nothing downloads until you confirm."),
            ))
            .font(medium(12.0))
            .color(t.text_muted),
        );
        if Button::new(Look::Secondary, tr("Install local engine"))
            .size(Size::Sm)
            .show(ui, t)
            .clicked()
        {
            panel.press_install_request();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn panel() -> RecordPanel {
        RecordPanel {
            participants: vec![
                PanelParticipant {
                    user_id: 1,
                    name: "Raka".into(),
                    noted: true,
                },
                PanelParticipant {
                    user_id: 2,
                    name: "Riko".into(),
                    noted: false,
                },
            ],
            ..Default::default()
        }
    }

    #[test]
    fn indicator_lights_only_on_confirmation() {
        let mut panel = panel();
        assert!(!panel.indicator_lit());
        let action = panel.press_start_recording().unwrap();
        assert_eq!(
            action,
            PanelAction::StartRecording {
                source: SourceChoice::Room
            }
        );
        assert!(
            !panel.indicator_lit(),
            "a click alone must not paint recording"
        );
        assert!(panel.press_start_recording().is_none(), "no double start");
        panel.confirm_recording(RecordingView {
            source: SourceChoice::Room,
            elapsed: Duration::from_secs(65),
            file_names: vec!["rapat.wav".into()],
        });
        assert!(panel.indicator_lit());
        assert_eq!(clock(Duration::from_secs(3661)), "01:01:01");
        // Leaving voice puts the indicator out and stops noting.
        panel.transcript_on = true;
        panel.on_voice_left();
        assert!(!panel.indicator_lit() && !panel.transcript_on);
        // A failed start stays dark and says why.
        panel.press_start_recording().unwrap();
        panel.recording_failed("disk penuh".into());
        assert!(!panel.indicator_lit());
        assert_eq!(panel.status_line, "disk penuh");
    }

    #[test]
    fn filter_and_keywords_come_from_the_rows() {
        let mut panel = panel();
        assert_eq!(panel.filter(), ParticipantFilter::Only(HashSet::from([1])));
        panel.participants[1].noted = true;
        assert_eq!(panel.filter(), ParticipantFilter::All);
        panel.keywords = "deadline, deploy ,".into();
        assert_eq!(panel.keyword_list(), vec!["deadline", "deploy"]);
        let action = panel.press_toggle_transcript();
        assert_eq!(
            action,
            PanelAction::StartTranscript {
                filter: ParticipantFilter::All,
                keywords: vec!["deadline".into(), "deploy".into()]
            }
        );
        assert_eq!(panel.press_toggle_transcript(), PanelAction::StopTranscript);
    }

    #[test]
    fn import_refuses_honestly_without_an_engine() {
        let mut panel = panel();
        panel.import_path = "rapat.wav".into();
        assert!(panel.press_import().is_none());
        assert!(panel.status_line.contains("Belum ada engine"));
        panel.engine = EngineStatus::Ready {
            name: "whisper.cpp lokal".into(),
        };
        panel.import_speaker = 1;
        match panel.press_import().unwrap() {
            PanelAction::ImportFile { path, speaker } => {
                assert_eq!(path, PathBuf::from("rapat.wav"));
                assert_eq!(speaker.name, "Riko");
            }
            other => panic!("wrong action {other:?}"),
        }
    }

    #[test]
    fn record_and_transcribe_is_one_click_and_stop_says_so() {
        let mut panel = panel();
        // No engine: honest refusal, nothing starts, no auto flag.
        assert!(panel.press_record_and_transcribe().is_empty());
        assert!(!panel.auto_transcribe && !panel.start_pending);
        panel.engine = EngineStatus::Ready {
            name: "whisper.cpp lokal".into(),
        };
        let actions = panel.press_record_and_transcribe();
        assert_eq!(panel.source, SourceChoice::PerParticipant);
        assert!(panel.auto_transcribe && panel.transcript_on);
        assert_eq!(panel.stop_label(), "Stop & transcribe");
        assert!(matches!(actions[0], PanelAction::StartTranscript { .. }));
        assert_eq!(
            actions[1],
            PanelAction::StartRecording {
                source: SourceChoice::PerParticipant
            }
        );
        // A failed start drops the auto promise with it.
        panel.recording_failed("disk penuh".into());
        assert!(!panel.auto_transcribe);
        assert_eq!(panel.stop_label(), "Stop recording");
    }

    #[test]
    fn install_needs_two_clicks_and_search_filters_display() {
        let mut panel = panel();
        // First click only shows consent; confirm is the download ask.
        assert!(panel.press_install_confirm().is_none());
        panel.press_install_request();
        assert!(panel.consent_pending);
        panel.press_install_batal();
        assert!(!panel.consent_pending);
        panel.press_install_request();
        assert_eq!(
            panel.press_install_confirm(),
            Some(PanelAction::InstallEngine)
        );
        assert!(!panel.consent_pending);
        panel.install_progress = Some(Progress {
            state: InstallState::Downloading {
                artifact: ArtifactId::Model,
            },
            artifact_downloaded: 10,
            artifact_total: 20,
            downloaded: 10,
            total: 20,
        });
        assert!(panel.install_busy());
        panel.install_progress.as_mut().unwrap().state = InstallState::Done;
        assert!(!panel.install_busy());

        let segment = |name: &str, text: &str| Segment {
            user_id: 1,
            name: name.into(),
            start: Duration::ZERO,
            end: Duration::from_secs(2),
            text: text.into(),
            marks: Vec::new(),
        };
        panel.segments = vec![
            segment("Raka", "Deploy besok pagi"),
            segment("Riko", "Siap, dicatat"),
        ];
        assert_eq!(panel.visible_segments().len(), 2);
        panel.search = "DEPLOY".into();
        assert_eq!(panel.visible_segments().len(), 1);
        panel.search = "riko".into();
        assert_eq!(panel.visible_segments()[0].name, "Riko");
        panel.search = "tidak ada".into();
        assert!(panel.visible_segments().is_empty());
    }

    #[test]
    fn delete_all_is_one_click_and_clears_the_view() {
        let mut panel = panel();
        panel.finished_files = vec!["rapat.wav".into()];
        assert_eq!(panel.press_delete_all(), PanelAction::DeleteAll);
        assert!(panel.finished_files.is_empty() && panel.segments.is_empty());
    }
}
