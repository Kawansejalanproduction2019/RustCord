//! Automatic gain control for the microphone, like Discord's (on in its Voice Isolation
//! profile, off in Studio).
//!
//! A quiet microphone is raised toward a steady speech level before noise suppression,
//! which otherwise mistakes soft speech for noise and turns it down further. The gain only
//! adapts while you speak (a voiced frame well above the background), and a limiter
//! keeps peaks under -1 dBFS. Between words the gain holds, so room noise is not pumped
//! up in the pauses. While the speakers are playing (the echo canceller's reference is
//! active) the gain may rise only a little: the canceller ducks your own voice while
//! the far end talks, and learning that ducked level would inflate the gain, so your
//! voice and the room blast out the moment the far end stops. The limiter still
//! protects peaks meanwhile, and
//! it feeds back into the gain state, so a loud frame ducks the gain itself instead of
//! the applied gain bouncing frame to frame (the crackle of a pumping limiter).
use crate::Frame;

/// The speech level (20 ms RMS, dBFS) the gain aims for: a typical Discord voice.
const TARGET_DB: f32 = -20.0;
/// The most a quiet microphone is raised.
const MAX_GAIN_DB: f32 = 30.0;
/// Gain changes per 20 ms frame of speech: up 10 dB/s, down 30 dB/s; the first second
/// of speech in a call converges at 50 dB/s. Speech far above the target (leaning in,
/// a shout after quiet speech) pulls the gain down at 75 dB/s, so the blast lasts a few
/// frames instead of half a second; the rise stays slow, so it cannot pump back up.
const RISE_DB: f32 = 0.2;
const FALL_DB: f32 = 0.6;
const ATTACK_DB: f32 = 1.5;
const START_DB: f32 = 1.0;
const START_FRAMES: u32 = 50;
/// A frame counts as speech this far above the background, and never below this level.
const SPEECH_ABOVE_FLOOR_DB: f32 = 10.0;
const QUIETEST_SPEECH_DB: f32 = -65.0;
/// ... and only from the third such frame in a row (60 ms): a vowel lasts, while a ringing
/// key strike or a stretch of noise that happens to look pitched is over by then.
const VOICED_FRAMES: u8 = 3;
/// How fast the background estimate rises again after it dropped (5 dB/s).
const FLOOR_RISE_DB: f32 = 0.1;
/// Limiter ceiling: -1 dBFS.
const PEAK: f32 = 0.891;

pub(crate) struct Agc {
    gain_db: f32,
    /// The linear gain the last frame ended on, so gain changes ramp instead of stepping.
    applied: f32,
    speech_db: Option<f32>,
    floor_db: f32,
    speech_frames: u32,
    /// Frames in a row that looked like a voice.
    voiced_frames: u8,
}

impl Default for Agc {
    fn default() -> Self {
        Self {
            gain_db: 0.0,
            applied: 1.0,
            speech_db: None,
            floor_db: -60.0,
            speech_frames: 0,
            voiced_frames: 0,
        }
    }
}

impl Agc {
    /// Raises `frame` in place; returns the gain it ended on, in dB. With `gain_cap`
    /// set (the speakers are playing) adaptation continues but the gain may rise only
    /// slowly and not past the cap: the canceller ducks your voice meanwhile, so the
    /// level it learns from is too quiet and the wanted gain too high. Falling and the
    /// limiter are never capped.
    pub fn apply(&mut self, frame: &mut Frame, gain_cap: Option<f32>) -> f32 {
        let level = crate::activity::level_db(frame);
        self.floor_db = level.min(self.floor_db + FLOOR_RISE_DB);
        let voice = level > QUIETEST_SPEECH_DB && level > self.floor_db + SPEECH_ABOVE_FLOOR_DB && voiced(frame);
        self.voiced_frames = if voice { self.voiced_frames.saturating_add(1) } else { 0 };
        if self.voiced_frames >= VOICED_FRAMES {
            // The estimate rises faster toward louder speech than it falls, so a
            // sudden loud passage is believed sooner instead of being averaged away
            // over the quiet speech before it.
            let speech = self.speech_db.map_or(level, |speech| {
                speech + (level - speech) * if level > speech { 0.08 } else { 0.05 }
            });
            self.speech_db = Some(speech);
            let step = if self.speech_frames < START_FRAMES { START_DB } else { RISE_DB };
            self.speech_frames = self.speech_frames.saturating_add(1);
            let wanted = (TARGET_DB - speech).clamp(0.0, MAX_GAIN_DB);
            let fall = if wanted < self.gain_db - 3.0 { ATTACK_DB } else { FALL_DB.max(step) };
            // Capped (the far end is playing): rise at a quarter rate, to the cap.
            let (wanted, step) = match gain_cap {
                Some(cap) => (wanted.min(cap), step.min(RISE_DB / 4.0)),
                None => (wanted, step),
            };
            self.gain_db += (wanted - self.gain_db).clamp(-fall, step);
        }
        let peak = frame
            .iter()
            .filter(|sample| sample.is_finite())
            .fold(0.0f32, |peak, sample| peak.max(sample.abs()));
        let ceiling = if peak > 0.0 { PEAK / peak } else { f32::MAX };
        // The limiter ducks the gain state, not just this frame: the next, quieter frame
        // then recovers at the slow rise rate instead of jumping straight back up.
        if ceiling.is_finite() {
            let ceiling_db = 20.0 * ceiling.log10();
            if ceiling_db < self.gain_db {
                self.gain_db = (self.gain_db + (ceiling_db - self.gain_db).clamp(-ATTACK_DB, 0.0)).max(-6.0);
            }
        }
        let end = 10f32.powf(self.gain_db / 20.0).min(ceiling);
        let start = self.applied.min(ceiling);
        if start != 1.0 || end != 1.0 {
            let step = (end - start) / frame.len() as f32;
            for (index, sample) in frame.iter_mut().enumerate() {
                *sample = (*sample * (start + step * index as f32)).clamp(-1.0, 1.0);
            }
        }
        self.applied = end;
        20.0 * end.log10()
    }
}

/// Pitched and mostly low, not a burst, as the send gate of Voice Isolation asks of a voice
/// (`settings.rs`). A fan that runs when the call begins or a key strike is as far above
/// the background as speech is, so the level alone can't tell them apart.
fn voiced(frame: &Frame) -> bool {
    let (crest, low, periodic) = crate::settings::voice_features(frame);
    periodic && low > 0.3 && crest < 0.6
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 200 Hz tone with `level_db` RMS.
    fn tone(level_db: f32, offset: usize) -> Frame {
        let amplitude = 10f32.powf(level_db / 20.0) * std::f32::consts::SQRT_2;
        std::array::from_fn(|i| {
            amplitude * (2.0 * std::f32::consts::PI * 200.0 * (offset + i) as f32 / 48_000.0).sin()
        })
    }

    #[test]
    fn quiet_speech_is_raised_to_the_target() {
        let mut agc = Agc::default();
        let mut gain = 0.0;
        // Three seconds of speech at -40 dBFS over a -70 dBFS room.
        for n in 0..150 {
            let mut frame = if n % 10 == 9 { tone(-70.0, n * 960) } else { tone(-40.0, n * 960) };
            gain = agc.apply(&mut frame, None);
        }
        assert!((gain - 20.0).abs() < 1.0, "raised by about 20 dB: {gain}");
        let mut frame = tone(-40.0, 0);
        agc.apply(&mut frame, None);
        let level = crate::activity::level_db(&frame);
        assert!((level - TARGET_DB).abs() < 1.5, "speech near the target: {level}");
    }

    #[test]
    fn background_alone_is_not_raised() {
        let mut agc = Agc::default();
        let mut gain = 0.0;
        for n in 0..500 {
            gain = agc.apply(&mut tone(-62.0, n * 960), None);
        }
        assert!(gain < 1.0, "steady room noise is not speech: {gain}");
    }

    /// Noise with `level_db` RMS (the same every run).
    fn noise(level_db: f32, seed: &mut u32) -> Frame {
        let amplitude = 10f32.powf(level_db / 20.0) * 3f32.sqrt();
        std::array::from_fn(|_| {
            *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            amplitude * ((*seed >> 8) as f32 / 8_388_608.0 - 1.0)
        })
    }

    #[test]
    fn a_fan_running_from_the_first_frame_is_not_raised() {
        let mut agc = Agc::default();
        let mut seed = 1;
        let mut gain = 0.0f32;
        // Ten seconds of a fan at -45 dBFS, there before the call began.
        for _ in 0..500 {
            gain = gain.max(agc.apply(&mut noise(-45.0, &mut seed), None));
        }
        assert!(gain < 1.0, "a fan is not speech: {gain}");
    }

    #[test]
    fn a_rumbling_fan_running_from_the_first_frame_is_not_raised() {
        let mut agc = Agc::default();
        let mut seed = 1;
        let mut gain = 0.0f32;
        let mut last = 0.0;
        // The same fan through a low-pass filter (about 400 Hz): mostly low, like a voice.
        for _ in 0..500 {
            let mut frame = noise(-20.0, &mut seed);
            for sample in &mut frame {
                last += 0.05 * (*sample - last);
                *sample = last;
            }
            gain = gain.max(agc.apply(&mut frame, None));
        }
        assert!(gain < 1.0, "a fan is not speech: {gain}");
    }

    #[test]
    fn key_strikes_that_ring_are_not_raised() {
        let mut agc = Agc::default();
        let mut seed = 1;
        let mut gain = 0.0f32;
        // A strike every 140 ms that leaves the desk ringing at 200 Hz for some 15 ms.
        for n in 0..500 {
            let mut frame = noise(-62.0, &mut seed);
            if n % 7 == 0 {
                for (i, sample) in frame.iter_mut().enumerate() {
                    let t = i as f32 / 48_000.0;
                    *sample += 0.1 * (2.0 * std::f32::consts::PI * 200.0 * t).sin() * (-t / 0.015).exp();
                }
            }
            gain = gain.max(agc.apply(&mut frame, None));
        }
        assert!(gain < 1.0, "typing is not speech: {gain}");
    }

    #[test]
    fn a_quiet_voice_in_syllables_is_raised() {
        let mut agc = Agc::default();
        let mut seed = 1;
        let mut gain = 0.0;
        // 120 Hz with overtones at about -40 dBFS, 200 ms on and 100 ms off, over a -65 dBFS room.
        for n in 0..300 {
            let mut frame = noise(-65.0, &mut seed);
            if n % 15 < 10 {
                for (i, sample) in frame.iter_mut().enumerate() {
                    let phase = 2.0 * std::f32::consts::PI * 120.0 * (n * 960 + i) as f32 / 48_000.0;
                    *sample += 0.01 * (phase.sin() + 0.6 * (2.0 * phase).sin() + 0.4 * (3.0 * phase).sin() + 0.2 * (5.0 * phase).sin());
                }
            }
            gain = agc.apply(&mut frame, None);
        }
        assert!((15.0..25.0).contains(&gain), "raised by about 20 dB: {gain}");
    }

    #[test]
    fn key_strikes_in_a_quiet_room_are_not_raised() {
        let mut agc = Agc::default();
        let mut seed = 1;
        let mut gain = 0.0f32;
        // A strike every 140 ms: a burst of noise that has died away after 5 ms.
        for n in 0..500 {
            let mut frame = noise(-62.0, &mut seed);
            if n % 7 == 0 {
                let strike = noise(-10.0, &mut seed);
                for (i, (sample, strike)) in frame.iter_mut().zip(strike).enumerate() {
                    *sample += strike * (-(i as f32) / 96.0).exp();
                }
            }
            gain = gain.max(agc.apply(&mut frame, None));
        }
        assert!(gain < 1.0, "typing is not speech: {gain}");
    }

    #[test]
    fn loud_speech_is_untouched_and_peaks_are_limited() {
        let mut agc = Agc::default();
        for n in 0..100 {
            let mut frame = tone(-12.0, n * 960);
            let before = frame;
            assert_eq!(agc.apply(&mut frame, None), 0.0);
            assert_eq!(frame, before);
        }
        // A raised quiet voice followed by a shout: the shout stays under the ceiling.
        let mut agc = Agc::default();
        for n in 0..150 {
            agc.apply(&mut tone(-40.0, n * 960), None);
        }
        let mut shout = tone(-6.0, 0);
        agc.apply(&mut shout, None);
        assert!(shout.iter().all(|sample| sample.abs() <= PEAK + 1e-4));
    }
#[test]
    fn capped_adaptation_does_not_learn_a_ducked_voice() {
        // Your voice at -30 dBFS learned alone: about +10 dB. The far end then talks
        // for four seconds and the echo canceller ducks you to -48; capped at +3 over
        // the learned gain, the gain must not climb toward +28 and blast when the far
        // end stops.
        let mut agc = Agc::default();
        let mut gain = 0.0;
        for n in 0..150 {
            gain = agc.apply(&mut tone(-30.0, n * 960), None);
        }
assert!((gain - 10.0).abs() < 1.5, "learned alone: {gain}");
        for n in 0..200 {
            gain = agc.apply(&mut tone(-48.0, n * 960), Some(13.0));
        }
        assert!(
            (9.5..=13.0).contains(&gain),
            "capped while the speakers play: {gain}"
        );
        // And a shout while frozen is still limited.
        let mut shout = tone(-6.0, 0);
        agc.apply(&mut shout, Some(13.0));
        assert!(shout.iter().all(|sample| sample.abs() <= PEAK + 1e-4));
    }

    #[test]
    fn a_sudden_loud_voice_pulls_the_gain_down_without_pumping() {
        // Quiet speech raised by about 18 dB, then speech 20 dB louder: the gain
        // must be back near 0 within half a second, peaks stay under the ceiling,
        // and the applied gain never jumps back up between frames (crackle).
        let mut agc = Agc::default();
        for n in 0..150 {
            agc.apply(&mut tone(-38.0, n * 960), None);
        }
        let mut gains = Vec::new();
        for n in 0..50 {
            let mut frame = tone(-18.0, n * 960);
            gains.push(agc.apply(&mut frame, None));
            assert!(
                frame.iter().all(|sample| sample.abs() <= PEAK + 1e-4),
                "peak over the ceiling"
            );
        }
        assert!(
            gains[24] < 3.0,
            "gain after 500 ms of loud speech: {}",
            gains[24]
        );
        for pair in gains.windows(2) {
            assert!(
                pair[1] - pair[0] <= RISE_DB + 0.01,
                "gain jumped back up: {pair:?}"
            );
        }
    }
}
