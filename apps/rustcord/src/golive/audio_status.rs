//! The Go Live audio warning (issue #665): when the share's system audio fails,
//! the stream keeps its picture and the user is told, once per failure, with the
//! choice to continue without audio or retry the capture. Before this the failure
//! was only logged and viewers heard silence the streamer knew nothing about.
//!
//! No whole-device loopback fallback is offered: it would capture RustCord's own
//! call playback and echo the other participants into the stream. Retrying restarts
//! the process loopback, which excludes RustCord; continuing without audio is
//! always safe.
//!
//! Fed by `RustCord::on_stream_audio_status`. The voice crate publishes the status
//! (`crates/voice/src/screen/audio_status.rs`); the one missing wire is its
//! re-export from `voice::lib` and a poll in `streams_tick`, which belong to
//! another lane.

/// What the running share's system audio is doing, as the voice crate reports it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ShareAudioState {
    #[default]
    NotRequested,
    Starting,
    Live,
    /// Running, but broader than asked (every application but RustCord is heard).
    Degraded,
    Failed,
    Stopped,
}

/// What the user can do about a share-audio warning.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioChoice {
    /// Keep streaming the picture; viewers hear no system audio.
    ContinueWithoutAudio,
    /// Restart the capture (process loopback again, never whole-device).
    RetryAudio,
}

impl AudioChoice {
    #[allow(dead_code)] // Until the stream menu renders the notice choices.
    pub fn label(self) -> &'static str {
        match self {
            AudioChoice::ContinueWithoutAudio => "Continue without audio",
            AudioChoice::RetryAudio => "Retry stream audio",
        }
    }
}

/// A warning to show once, and to keep on the stream's menu until it is answered
/// or the audio recovers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioNotice {
    pub message: String,
    pub choices: &'static [AudioChoice],
    /// The failure episode this belongs to (the voice crate counts them).
    pub episode: u64,
}

const FAILED_CHOICES: &[AudioChoice] =
    &[AudioChoice::ContinueWithoutAudio, AudioChoice::RetryAudio];
const DEGRADED_CHOICES: &[AudioChoice] = &[AudioChoice::ContinueWithoutAudio];

/// Watches share-audio status for one stream: warns once per episode, forgets the
/// warning when audio is live again or no longer requested.
#[derive(Clone, Debug, Default)]
pub struct AudioWatch {
    warned_episode: u64,
    notice: Option<AudioNotice>,
}

impl AudioWatch {
    pub fn notice(&self) -> Option<&AudioNotice> {
        self.notice.as_ref()
    }

    /// One status poll. Returns the warning to toast when a new episode begins;
    /// the same notice stays available from [`AudioWatch::notice`] for the menu.
    /// `requested` is whether this stream asked for system audio at all.
    pub fn observe(
        &mut self,
        requested: bool,
        state: ShareAudioState,
        episode: u64,
        reason: Option<&str>,
    ) -> Option<AudioNotice> {
        if !requested || matches!(state, ShareAudioState::NotRequested | ShareAudioState::Live) {
            self.notice = None;
            return None;
        }
        let notice = match state {
            ShareAudioState::Failed => AudioNotice {
                message: match reason {
                    Some(reason) => format!(
                        "Stream audio stopped: {reason}. Viewers hear no sound from your screen."
                    ),
                    None => {
                        "Stream audio stopped. Viewers hear no sound from your screen.".to_string()
                    }
                },
                choices: FAILED_CHOICES,
                episode,
            },
            ShareAudioState::Degraded => AudioNotice {
                message: match reason {
                    Some(reason) => format!("Stream audio: {reason}."),
                    None => {
                        "Stream audio is capturing more than the shared application.".to_string()
                    }
                },
                choices: DEGRADED_CHOICES,
                episode,
            },
            // Starting/Stopped are not warnings: a change of source passes through
            // both, and a real failure arrives as Failed before teardown.
            _ => return None,
        };
        let fresh = episode != self.warned_episode;
        self.warned_episode = episode;
        self.notice = Some(notice.clone());
        fresh.then_some(notice)
    }

    /// The user answered the warning (either choice): it leaves the menu, and the
    /// same episode does not warn again if the status is still Failed while the
    /// change takes effect.
    pub fn acknowledge(&mut self) {
        self.notice = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_warns_once_per_episode_with_both_choices() {
        let mut watch = AudioWatch::default();
        let notice = watch
            .observe(
                true,
                ShareAudioState::Failed,
                1,
                Some("process loopback refused"),
            )
            .expect("first failure warns");
        assert!(
            notice.message.contains("process loopback refused"),
            "{}",
            notice.message
        );
        assert!(notice.message.contains("no sound"), "{}", notice.message);
        assert_eq!(notice.choices, FAILED_CHOICES);
        // Polling the same failure does not toast again, but the menu keeps it.
        assert!(
            watch
                .observe(
                    true,
                    ShareAudioState::Failed,
                    1,
                    Some("process loopback refused")
                )
                .is_none()
        );
        assert!(watch.notice().is_some());
        // Answered: gone from the menu, still no repeat toast for this episode.
        watch.acknowledge();
        assert!(watch.notice().is_none());
        assert!(
            watch
                .observe(true, ShareAudioState::Failed, 1, None)
                .is_none()
        );
        // A later, separate failure warns again.
        assert!(
            watch
                .observe(true, ShareAudioState::Failed, 2, None)
                .is_some()
        );
    }

    #[test]
    fn healthy_or_unrequested_audio_never_warns_and_clears_the_notice() {
        let mut watch = AudioWatch::default();
        assert!(
            watch
                .observe(true, ShareAudioState::Starting, 1, None)
                .is_none()
        );
        assert!(
            watch
                .observe(true, ShareAudioState::Stopped, 1, None)
                .is_none()
        );
        assert!(
            watch
                .observe(false, ShareAudioState::Failed, 1, Some("x"))
                .is_none()
        );
        assert!(
            watch
                .observe(true, ShareAudioState::Failed, 1, Some("x"))
                .is_some()
        );
        assert!(
            watch
                .observe(true, ShareAudioState::Live, 1, None)
                .is_none()
        );
        assert!(
            watch.notice().is_none(),
            "recovered audio clears the warning"
        );
    }

    #[test]
    fn degraded_audio_warns_without_offering_a_retry_that_changes_nothing() {
        let mut watch = AudioWatch::default();
        let notice = watch
            .observe(
                true,
                ShareAudioState::Degraded,
                3,
                Some("every application except RustCord is heard"),
            )
            .expect("degradation warns");
        assert!(
            notice.message.contains("every application"),
            "{}",
            notice.message
        );
        assert_eq!(notice.choices, DEGRADED_CHOICES);
        // It can still escalate to a failure, which warns as its own episode.
        assert!(
            watch
                .observe(true, ShareAudioState::Failed, 4, Some("loopback died"))
                .is_some()
        );
    }
}
