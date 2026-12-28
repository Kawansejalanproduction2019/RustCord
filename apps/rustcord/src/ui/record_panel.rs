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
    timestamp, EngineStatus, KeywordAlert, Mark, Participant, ParticipantFilter, Segment, Summary,
    NO_ENGINE_MESSAGE,
};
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
        self.status_line = reason;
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
        self.finished_files.clear();
        self.status_line = "Rekaman dan catatan dihapus.".to_string();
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
            if Button::new(Look::Critical, tr("Stop recording"))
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
    if !panel.summary.decisions.is_empty() || !panel.summary.tasks.is_empty() {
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

    // The transcript itself.
    if !panel.segments.is_empty() {
        ui.add_space(6.0);
        ScrollArea::vertical()
            .id_salt("record_panel_transcript")
            .max_height(220.0)
            .stick_to_bottom(true)
            .show(ui, |ui| {
                for segment in &panel.segments {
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
    fn delete_all_is_one_click_and_clears_the_view() {
        let mut panel = panel();
        panel.finished_files = vec!["rapat.wav".into()];
        assert_eq!(panel.press_delete_all(), PanelAction::DeleteAll);
        assert!(panel.finished_files.is_empty() && panel.segments.is_empty());
    }
}
