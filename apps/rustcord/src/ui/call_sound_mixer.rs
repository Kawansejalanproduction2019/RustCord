//! Default User Volume and the call sound mixer: one default volume for
//! people whose own "User Volume" was never set, and separate volumes for
//! the ringtone and the call cues (mute, join, leave…) instead of both
//! following the notification volume.
//!
//! Every choice is an `Option`: `None` keeps today's behaviour exactly
//! (100 % for a new person, the notification volume for rings and cues),
//! so an old config file, or a reset, changes nothing. A person's saved
//! volume always wins over the default, including a saved 100 %.
//!
//! This module owns the choices and their arithmetic only. Storing them
//! (a `call_sound_mixer` field on the voice prefs) and feeding the gains
//! to the call are the app's side; see the integration notes where this
//! module is declared.

use crate::style::Theme;
use eframe::egui::{self, pos2, vec2, Align2, CursorIcon, Sense, Ui};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// The mixer choices, as saved. Percents, like every other volume here.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CallSoundMixer {
    /// Volume for someone with no saved "User Volume" of their own
    /// (0 to the voice volume limit). `None`: 100 %, as before.
    pub default_user_volume: Option<f32>,
    /// Incoming and outgoing ring volume (0–100), on top of the output
    /// volume. `None`: follows the notification volume, as before.
    pub ringtone_volume: Option<f32>,
    /// Call cue volume (0–100: mute, deafen, join, leave…), on top of
    /// the output volume. `None`: follows the notification volume.
    pub call_cue_volume: Option<f32>,
}

/// A percent worth keeping: finite and inside `0..=max`. Anything else
/// (a hand-edited config, a NaN) reads as unset rather than as silence
/// or a blast.
fn sane(percent: Option<f32>, max: f32) -> Option<f32> {
    percent.filter(|p| p.is_finite()).map(|p| p.clamp(0.0, max.max(0.0)))
}

impl CallSoundMixer {
    /// The default for a new person, cleaned up (`None`: 100 %).
    pub fn default_user_volume(&self, limit: f32) -> Option<f32> {
        sane(self.default_user_volume, limit)
    }

    /// Someone's volume percent: their saved one if they have one —
    /// never overwritten by the default — else the default, else 100.
    pub fn effective_user_volume(&self, saved: Option<f32>, limit: f32) -> f32 {
        sane(saved, limit).or_else(|| self.default_user_volume(limit)).unwrap_or(100.0).clamp(0.0, limit.max(0.0))
    }

    /// What to store when someone's slider is let go at `percent`: nothing
    /// while it sits on the effective default (so they follow the default
    /// if it changes later, and a reset is just removing the entry), the
    /// percent itself otherwise. In particular an explicit 100 % is kept
    /// while the default is something else, instead of snapping back.
    pub fn stored_user_volume(&self, percent: f32, limit: f32) -> Option<f32> {
        let percent = sane(Some(percent), limit)?;
        let default = self.effective_user_volume(None, limit);
        ((percent - default).abs() >= 0.5).then_some(percent)
    }

    /// Forget someone's own volume: they go back to the default. Returns
    /// whether there was anything to forget.
    pub fn reset_user_volume(saved: &mut HashMap<u64, f32>, user: u64) -> bool {
        saved.remove(&user).is_some()
    }

    /// Everyone back to today's behaviour: new people at 100 %, rings
    /// and cues on the notification volume. Saved per-person volumes
    /// are not touched.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// How loud the ring plays, as a gain: the output volume times the
    /// ringtone volume, or times the notification gain while unset
    /// (which is exactly the old shared cue volume).
    pub fn ringtone_gain(&self, output_percent: f32, notification_gain: f32) -> f32 {
        self.sound_gain(self.ringtone_volume, output_percent, notification_gain)
    }

    /// How loud a call cue plays, as a gain; see [`Self::ringtone_gain`].
    /// Message sounds are not cues and keep the notification volume.
    pub fn call_cue_gain(&self, output_percent: f32, notification_gain: f32) -> f32 {
        self.sound_gain(self.call_cue_volume, output_percent, notification_gain)
    }

    fn sound_gain(&self, own: Option<f32>, output_percent: f32, notification_gain: f32) -> f32 {
        let output = if output_percent.is_finite() { (output_percent / 100.0).clamp(0.0, 2.0) } else { 1.0 };
        match sane(own, 100.0) {
            Some(percent) => output * percent / 100.0,
            None => output * if notification_gain.is_finite() { notification_gain.clamp(0.0, 1.0) } else { 1.0 },
        }
    }

    /// The playback gain (0.0–5.0) to send the call for `user`: 0 while
    /// muted for you, else their effective volume.
    pub fn playback_gain(&self, user: u64, saved: &HashMap<u64, f32>, local_mutes: &HashSet<u64>, limit: f32) -> f32 {
        if local_mutes.contains(&user) {
            0.0
        } else {
            self.effective_user_volume(saved.get(&user).copied(), limit) / 100.0
        }
    }

    /// The gains to send when a call starts (or someone joins it): every
    /// participant whose gain is not the call's built-in 1.0 — a saved
    /// volume, a local mute, or the default when it is not 100 %.
    /// Participants are deduplicated, in the order given.
    pub fn join_gains(&self, participants: &[u64], saved: &HashMap<u64, f32>, local_mutes: &HashSet<u64>, limit: f32) -> Vec<(u64, f32)> {
        let mut seen = HashSet::new();
        participants
            .iter()
            .copied()
            .filter(|user| seen.insert(*user))
            .map(|user| (user, self.playback_gain(user, saved, local_mutes, limit)))
            .filter(|(_, gain)| (*gain - 1.0).abs() > f32::EPSILON)
            .collect()
    }
}

/// What a frame of [`mixer_rows`] did: `changed` while a slider moves
/// (apply it live), `done` when it is let go or reset (save it).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MixerEdit {
    pub changed: bool,
    pub done: bool,
}

/// The mixer's three sliders and its reset, in a voice menu's shape.
/// An unset choice shows the value it inherits (`notification_percent`
/// for rings and cues, 100 for a new person); moving its slider makes
/// it its own. `limit` is the voice volume limit, in percent.
pub fn mixer_rows(ui: &mut Ui, t: &Theme, mixer: &mut CallSoundMixer, limit: f32, notification_percent: f32) -> MixerEdit {
    let mut edit = MixerEdit::default();
    let mut row = |ui: &mut Ui, id: &str, label: &str, slot: &mut Option<f32>, inherited: f32, max: f32| {
        let mut value = sane(*slot, max).unwrap_or(inherited).clamp(0.0, max);
        let (changed, done) = crate::ui::voice_menu::slider_row(ui, t, egui::Id::new(id), label, &mut value, max);
        if changed || done {
            *slot = Some(value);
            edit.changed |= changed;
            edit.done |= done;
        }
    };
    row(ui, "mixer_default_user_volume", "Default User Volume", &mut mixer.default_user_volume, 100.0, limit.max(0.0));
    row(ui, "mixer_ringtone_volume", "Ringtone Volume", &mut mixer.ringtone_volume, notification_percent.clamp(0.0, 100.0), 100.0);
    row(ui, "mixer_call_cue_volume", "Call Sounds Volume", &mut mixer.call_cue_volume, notification_percent.clamp(0.0, 100.0), 100.0);
    if !mixer.is_default() {
        let label = crate::i18n::tr("Reset Call Sounds");
        let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 36.0), Sense::click());
        let fg = if resp.hovered() {
            ui.painter().rect_filled(rect, 4.0, crate::style::overlay(0.16));
            t.header_primary
        } else {
            t.text_normal
        };
        ui.painter_at(rect).text(pos2(rect.left() + 8.0, rect.center().y), Align2::LEFT_CENTER, label, crate::style::medium(14.0), fg);
        if resp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
            mixer.reset();
            edit.changed = true;
            edit.done = true;
        }
    }
    edit
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mixer() -> CallSoundMixer {
        CallSoundMixer { default_user_volume: Some(60.0), ringtone_volume: Some(25.0), call_cue_volume: None }
    }

    #[test]
    fn a_saved_volume_is_never_overwritten_by_the_default() {
        let m = mixer();
        // New person: the default. Set before: theirs, 100 included.
        assert_eq!(m.effective_user_volume(None, 200.0), 60.0);
        assert_eq!(m.effective_user_volume(Some(150.0), 200.0), 150.0);
        assert_eq!(m.effective_user_volume(Some(100.0), 200.0), 100.0);
        assert_eq!(m.effective_user_volume(Some(0.0), 200.0), 0.0);
        // No default chosen: 100, as before this existed.
        assert_eq!(CallSoundMixer::default().effective_user_volume(None, 200.0), 100.0);
        // The limit caps both, and nonsense reads as unset.
        assert_eq!(m.effective_user_volume(Some(500.0), 200.0), 200.0);
        assert_eq!(m.effective_user_volume(Some(f32::NAN), 200.0), 60.0);
        let broken = CallSoundMixer { default_user_volume: Some(f32::INFINITY), ..Default::default() };
        assert_eq!(broken.effective_user_volume(None, 200.0), 100.0);
    }

    #[test]
    fn storing_keeps_an_explicit_hundred_and_forgets_the_default() {
        let m = mixer();
        // Dragged to 100 while the default is 60: kept, no snap-back.
        assert_eq!(m.stored_user_volume(100.0, 200.0), Some(100.0));
        // Dragged back onto the default: forgotten, follows it again.
        assert_eq!(m.stored_user_volume(60.0, 200.0), None);
        assert_eq!(m.stored_user_volume(60.4, 200.0), None);
        // With no default, 100 is the default and stays unstored.
        assert_eq!(CallSoundMixer::default().stored_user_volume(100.0, 200.0), None);
        assert_eq!(CallSoundMixer::default().stored_user_volume(80.0, 200.0), Some(80.0));
        assert_eq!(m.stored_user_volume(f32::NAN, 200.0), None);
    }

    #[test]
    fn reset_returns_one_person_and_the_whole_mixer() {
        let mut saved = HashMap::from([(7, 150.0), (8, 100.0)]);
        assert!(CallSoundMixer::reset_user_volume(&mut saved, 7));
        assert!(!CallSoundMixer::reset_user_volume(&mut saved, 7));
        assert_eq!(saved, HashMap::from([(8, 100.0)]));
        // After the reset they hear the default, not 100.
        assert_eq!(mixer().effective_user_volume(saved.get(&7).copied(), 200.0), 60.0);
        let mut m = mixer();
        assert!(!m.is_default());
        m.reset();
        assert!(m.is_default());
        assert_eq!(m.effective_user_volume(None, 200.0), 100.0);
    }

    #[test]
    fn rings_and_cues_are_separate_and_inherit_until_set() {
        let m = mixer();
        // Ringtone has its own 25 %; cues still follow notifications.
        assert_eq!(m.ringtone_gain(100.0, 0.8), 0.25);
        assert_eq!(m.call_cue_gain(100.0, 0.8), 0.8);
        // Both sit on top of the output volume, like the old shared gain.
        assert_eq!(m.ringtone_gain(50.0, 0.8), 0.125);
        assert_eq!(m.call_cue_gain(50.0, 0.8), 0.4);
        // Unset everywhere is exactly the old cue volume.
        let old = CallSoundMixer::default();
        assert_eq!(old.ringtone_gain(150.0, 0.8), 1.5 * 0.8);
        assert_eq!(old.call_cue_gain(150.0, 0.8), 1.5 * 0.8);
        // A ringtone silenced on purpose stays silent.
        let silent = CallSoundMixer { ringtone_volume: Some(0.0), ..Default::default() };
        assert_eq!(silent.ringtone_gain(100.0, 1.0), 0.0);
    }

    #[test]
    fn join_gains_cover_new_people_saved_people_and_mutes_once() {
        let m = mixer();
        let saved = HashMap::from([(2, 150.0), (3, 100.0)]);
        let mutes = HashSet::from([4]);
        // 1 is new (default 60), 2 saved, 3 saved at exactly 100 (the
        // call's own gain, nothing to send), 4 muted, 1 again ignored.
        assert_eq!(m.join_gains(&[1, 2, 3, 4, 1], &saved, &mutes, 200.0), vec![(1, 0.6), (2, 1.5), (4, 0.0)]);
        // No default and nobody saved: nothing to send, as before.
        assert!(CallSoundMixer::default().join_gains(&[1, 2], &HashMap::new(), &HashSet::new(), 200.0).is_empty());
    }

    #[test]
    fn an_old_config_without_the_mixer_reads_as_unset() {
        let m: CallSoundMixer = serde_json::from_str("{}").unwrap();
        assert!(m.is_default());
        let m: CallSoundMixer = serde_json::from_str(r#"{"default_user_volume":60.0}"#).unwrap();
        assert_eq!(m.default_user_volume, Some(60.0));
        assert_eq!(m.ringtone_volume, None);
    }
}
