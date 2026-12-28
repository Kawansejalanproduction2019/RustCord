// RustCord addition (not from Serein); MIT OR Apache-2.0 like the rest of the crate.
//! The receive-side mixer: what you hear, shaped per participant, entirely on
//! this side of the call. It works the same against the official Discord
//! client, because nothing here is sent anywhere: each decoded voice is
//! levelled, equalised, panned and (only where asked) denoised before the
//! voices are summed, in `mixer.rs`.
//!
//! The person's own "User Volume" (and the fork.10 default for someone never
//! set) stays the base gain and is applied last, exactly as before; everything
//! here multiplies on top of it, so a local mute (volume 0) is still silence
//! and a saved volume still means what it meant. With every choice at its
//! default the output is the old mix, sample for sample.

use crate::Frame;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

/// How far a non-focus voice (and a call cue) drops while the focus speaks
/// in Smart Mix: -12 dB, clearly behind but still understandable.
pub const DUCK_GAIN: f32 = 0.251_188_64;
/// The speech level (20 ms RMS, dBFS) Auto Loudness levels voices toward:
/// the same target the microphone gain control aims for (`agc.rs`).
const TARGET_DB: f32 = -20.0;
/// The most Auto Loudness raises a quiet voice / lowers a loud one.
const MAX_RAISE_DB: f32 = 18.0;
const MAX_LOWER_DB: f32 = -12.0;
/// A frame counts toward a voice's level only above this: pauses and room
/// tone between words must not drag the estimate (and the gain) around.
const VOICED_FLOOR_DB: f32 = -50.0;
/// Gain movement per 20 ms frame once settled: up 1.5 dB/s, down 3 dB/s.
/// Slow enough that syllables, phrases and pauses never pump (measured on
/// a loud/quiet/pause phrase pattern: under 1 dB of gain movement), fast
/// enough that a person who moves away from their microphone is caught
/// within seconds. The first half second of speech converges faster, so a
/// voice 12 dB off is level before its first sentence ends.
const RISE_DB: f32 = 0.03;
const FALL_DB: f32 = 0.06;
const SETTLE_DB: f32 = 0.5;
const SETTLE_FRAMES: u32 = 25;
/// Smart Mix duck movement per frame, as a fraction of the remaining gap:
/// down in about 100 ms, back up over about half a second, so the room
/// breathes instead of snapping.
const DUCK_ATTACK: f32 = 0.22;
const DUCK_RELEASE: f32 = 0.045;

/// One participant's receive choices. The default is flat and centred.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct UserReceiveMix {
    /// Bass / mid / treble, in dB, each `-12.0..=12.0` (200 Hz shelf,
    /// 1 kHz peak, 4 kHz shelf).
    pub eq_db: [f32; 3],
    /// Stereo position, `-1.0` (hard left) to `1.0` (hard right); 0 centred.
    pub pan: f32,
    /// RNNoise on this person's voice only, for a noisy room or fan.
    pub denoise: bool,
}

impl UserReceiveMix {
    fn sane(self) -> Self {
        let band = |db: f32| {
            if db.is_finite() {
                db.clamp(-12.0, 12.0)
            } else {
                0.0
            }
        };
        Self {
            eq_db: self.eq_db.map(band),
            pan: if self.pan.is_finite() {
                self.pan.clamp(-1.0, 1.0)
            } else {
                0.0
            },
            denoise: self.denoise,
        }
    }
    fn is_flat(&self) -> bool {
        self.eq_db == [0.0; 3] && self.pan == 0.0 && !self.denoise
    }
}

/// The receive mixer choices for a call.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ReceiveMix {
    /// Level every voice toward the same loudness, slowly (no pumping).
    pub loudness: bool,
    /// While the focus speaks, everyone else (and call cues) duck smoothly.
    pub smart: bool,
    /// Who Smart Mix focuses on; `None` follows whoever is speaking
    /// (the loudest current voice, held while they keep talking).
    pub focus: Option<u64>,
    /// Per-person EQ / pan / denoise; anyone absent is flat and centred.
    pub users: Vec<(u64, UserReceiveMix)>,
}

impl ReceiveMix {
    pub(crate) fn user(&self, user: u64) -> UserReceiveMix {
        self.users
            .iter()
            .find(|(id, _)| *id == user)
            .map_or_else(UserReceiveMix::default, |(_, mix)| mix.sane())
    }
    /// Nothing chosen: the mix must stay exactly what it was before this
    /// existed, so the mixer can take its old path.
    pub(crate) fn is_default(&self) -> bool {
        !self.loudness && !self.smart && self.users.iter().all(|(_, mix)| mix.sane().is_flat())
    }
    fn sane(mut self) -> Self {
        self.users.retain(|(user, _)| *user != 0);
        // One entry per person, the first: `user()` reads the first match,
        // so a later duplicate would be dead weight that looks like a choice.
        let mut seen = std::collections::HashSet::new();
        self.users.retain(|(user, _)| seen.insert(*user));
        self.users.truncate(256);
        for (_, mix) in &mut self.users {
            *mix = mix.sane();
        }
        if self.focus == Some(0) {
            self.focus = None;
        }
        self
    }
}

/// The choices in effect, process-wide like the audio settings and voice
/// effects: there is one call at a time, and a change lands on the next
/// 20 ms frame. The media loop only re-reads when the revision moves.
static CURRENT: Mutex<Option<Arc<ReceiveMix>>> = Mutex::new(None);
static REVISION: AtomicU64 = AtomicU64::new(0);

/// Apply receive mixer choices to the running and future calls.
pub fn set_receive_mix(mix: ReceiveMix) {
    let mix = Arc::new(mix.sane());
    *CURRENT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(mix);
    REVISION.fetch_add(1, Ordering::Release);
}

/// The choices currently in effect.
pub fn receive_mix() -> ReceiveMix {
    current().as_ref().clone()
}

pub(crate) fn revision() -> u64 {
    REVISION.load(Ordering::Acquire)
}

pub(crate) fn current() -> Arc<ReceiveMix> {
    CURRENT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
        .unwrap_or_default()
}

/// One RBJ biquad (Direct Form I), 48 kHz.
#[derive(Clone, Copy, Default)]
struct Biquad {
    b: [f32; 3],
    a: [f32; 2],
    x: [f32; 2],
    y: [f32; 2],
}

impl Biquad {
    fn shelf(freq: f32, db: f32, low: bool) -> Self {
        let a = 10f32.powf(db / 40.0);
        let w = 2.0 * std::f32::consts::PI * freq / 48_000.0;
        let (sin, cos) = w.sin_cos();
        // Shelf slope S = 0.9, as in the usual three-band voice EQ.
        let alpha = sin / 2.0 * ((a + 1.0 / a) * (1.0 / 0.9 - 1.0) + 2.0).sqrt();
        let root = 2.0 * a.sqrt() * alpha;
        let (b, acoef) = if low {
            (
                [
                    a * ((a + 1.0) - (a - 1.0) * cos + root),
                    2.0 * a * ((a - 1.0) - (a + 1.0) * cos),
                    a * ((a + 1.0) - (a - 1.0) * cos - root),
                ],
                [
                    (a + 1.0) + (a - 1.0) * cos + root,
                    -2.0 * ((a - 1.0) + (a + 1.0) * cos),
                    (a + 1.0) + (a - 1.0) * cos - root,
                ],
            )
        } else {
            (
                [
                    a * ((a + 1.0) + (a - 1.0) * cos + root),
                    -2.0 * a * ((a - 1.0) + (a + 1.0) * cos),
                    a * ((a + 1.0) + (a - 1.0) * cos - root),
                ],
                [
                    (a + 1.0) - (a - 1.0) * cos + root,
                    2.0 * ((a - 1.0) - (a + 1.0) * cos),
                    (a + 1.0) - (a - 1.0) * cos - root,
                ],
            )
        };
        Self::from(b, acoef)
    }
    fn peak(freq: f32, db: f32, q: f32) -> Self {
        let a = 10f32.powf(db / 40.0);
        let w = 2.0 * std::f32::consts::PI * freq / 48_000.0;
        let (sin, cos) = w.sin_cos();
        let alpha = sin / (2.0 * q);
        Self::from(
            [1.0 + alpha * a, -2.0 * cos, 1.0 - alpha * a],
            [1.0 + alpha / a, -2.0 * cos, 1.0 - alpha / a],
        )
    }
    fn from(b: [f32; 3], a: [f32; 3]) -> Self {
        Self {
            b: [b[0] / a[0], b[1] / a[0], b[2] / a[0]],
            a: [a[1] / a[0], a[2] / a[0]],
            x: [0.0; 2],
            y: [0.0; 2],
        }
    }
    fn process(&mut self, sample: f32) -> f32 {
        let out = self.b[0] * sample + self.b[1] * self.x[0] + self.b[2] * self.x[1]
            - self.a[0] * self.y[0]
            - self.a[1] * self.y[1];
        self.x = [sample, self.x[0]];
        // A non-finite sample must not poison the filter for good.
        self.y = [if out.is_finite() { out } else { 0.0 }, self.y[0]];
        self.y[0]
    }
    fn reset(&mut self) {
        self.x = [0.0; 2];
        self.y = [0.0; 2];
    }
}

/// Per-participant receive processing state, kept with their decoder in
/// `mixer.rs`. Everything is allocated lazily: a flat, centred, undenoised
/// voice costs one gain multiply, as before.
#[derive(Default)]
pub(crate) struct Chain {
    eq: [Biquad; 3],
    eq_db: [f32; 3],
    denoiser: Option<Box<nnnoiseless::DenoiseState<'static>>>,
    /// Estimated speech level (dBFS) and the loudness gain it asks for.
    speech_db: Option<f32>,
    loudness_db: f32,
    voiced_frames: u32,
    /// Smart Mix duck gain, smoothed; ramps across each frame from
    /// `duck_from` so the change never clicks.
    duck: f32,
    duck_from: f32,
    /// The total gain the last frame ended on (for the intra-frame ramp).
    applied: f32,
    /// The last frame was shaped, so switching shaping off ramps back to
    /// the base gain instead of stepping to it mid-word.
    was_shaped: bool,
    /// Level of the last frame as heard (after denoise), for Smart Mix:
    /// a denoised fan must not outrank a voice on its raw level.
    heard_db: Option<f32>,
}

impl Chain {
    pub fn new() -> Self {
        Self {
            duck: 1.0,
            duck_from: 1.0,
            applied: 1.0,
            ..Default::default()
        }
    }

    /// Forget filter and denoiser state (the call stalled or deafened);
    /// the learned level and gains stay, so voices return already level.
    pub fn clear(&mut self) {
        for band in &mut self.eq {
            band.reset();
        }
        self.denoiser = None;
    }

    /// Learn from one frame's raw level (before any gain here). Called even
    /// while the person is muted for you, so unmuting is already level;
    /// silence and pauses teach nothing, which is what stops the pumping.
    pub fn observe(&mut self, rms_db: f32, loudness: bool) {
        if !loudness || !rms_db.is_finite() || rms_db <= VOICED_FLOOR_DB {
            return;
        }
        // The estimate believes a louder passage sooner than a quieter one,
        // and otherwise moves slowly: it tracks the voice, not syllables.
        let speech = self.speech_db.map_or(rms_db, |speech| {
            speech + (rms_db - speech) * if rms_db > speech { 0.03 } else { 0.015 }
        });
        self.speech_db = Some(speech);
        self.voiced_frames = self.voiced_frames.saturating_add(1);
        let wanted = (TARGET_DB - speech).clamp(MAX_LOWER_DB, MAX_RAISE_DB);
        let (rise, fall) = if self.voiced_frames <= SETTLE_FRAMES {
            (SETTLE_DB, SETTLE_DB)
        } else {
            (RISE_DB, FALL_DB)
        };
        self.loudness_db += (wanted - self.loudness_db).clamp(-fall, rise);
    }

    /// Move the Smart Mix duck one frame toward `target` (1.0 or
    /// [`DUCK_GAIN`]). Called every tick, speaking or not, so a ducked
    /// voice recovers even while it is silent.
    pub fn tick_duck(&mut self, target: f32) {
        self.duck_from = self.duck;
        let rate = if target < self.duck {
            DUCK_ATTACK
        } else {
            DUCK_RELEASE
        };
        self.duck += (target - self.duck) * rate;
        if (self.duck - target).abs() < 0.001 {
            self.duck = target;
        }
    }

    #[cfg(test)]
    pub fn duck_gain(&self) -> f32 {
        self.duck
    }
    #[cfg(test)]
    pub fn loudness_db(&self) -> f32 {
        self.loudness_db
    }
    pub fn heard_db(&self) -> Option<f32> {
        self.heard_db
    }

    /// Process one assembled 20 ms mono frame in place and add it to the
    /// stereo mix at `base_gain` (the person's User Volume, already
    /// resolved) with their EQ, pan, denoise, loudness and duck applied.
    /// Gains ramp across the frame from where the last one ended.
    pub fn mix_into(
        &mut self,
        frame: &mut Frame,
        filled: usize,
        out: &mut crate::Stereo,
        mix: UserReceiveMix,
        loudness: bool,
        base_gain: f32,
    ) {
        if mix.denoise {
            self.denoise(frame);
            // Loudness learns from the voice as heard, not from the fan
            // RNNoise just took out; the mixer skips its raw observation
            // for a denoised, audible voice so this is not counted twice.
            let filled = filled.clamp(1, frame.len());
            let energy: f32 = frame[..filled]
                .iter()
                .filter(|s| s.is_finite())
                .map(|s| s * s)
                .sum();
            self.heard_db =
                Some((10.0 * (energy / filled as f32).max(1e-12).log10()).clamp(-100.0, 0.0));
            self.observe(self.heard_db.unwrap(), loudness);
        } else {
            self.heard_db = None;
            if self.denoiser.is_some() {
                // Toggled off: free it, and the voice is dry from this frame.
                self.denoiser = None;
            }
        }
        if mix.eq_db != self.eq_db {
            self.eq_db = mix.eq_db;
            // Keep the filter state: changing a slider mid-word must not
            // restart the bands and thump.
            let state = [
                (self.eq[0].x, self.eq[0].y),
                (self.eq[1].x, self.eq[1].y),
                (self.eq[2].x, self.eq[2].y),
            ];
            self.eq = [
                Biquad::shelf(200.0, mix.eq_db[0], true),
                Biquad::peak(1_000.0, mix.eq_db[1], 0.9),
                Biquad::shelf(4_000.0, mix.eq_db[2], false),
            ];
            for (band, (x, y)) in self.eq.iter_mut().zip(state) {
                band.x = x;
                band.y = y;
            }
        }
        let eq_on = mix.eq_db != [0.0; 3];
        let loud = if loudness {
            10f32.powf(self.loudness_db / 20.0)
        } else {
            1.0
        };
        // Constant-power pan, normalised so centre is unity on both sides
        // (the old mix) and hard left/right is +3 dB on that side alone.
        let (left, right) = if mix.pan == 0.0 {
            (1.0, 1.0) // Centre is the old mix exactly, not cos(pi/4)*sqrt(2).
        } else if mix.pan == -1.0 {
            (std::f32::consts::SQRT_2, 0.0)
        } else if mix.pan == 1.0 {
            (0.0, std::f32::consts::SQRT_2)
        } else {
            let angle = (mix.pan + 1.0) * std::f32::consts::FRAC_PI_4;
            (
                angle.cos() * std::f32::consts::SQRT_2,
                angle.sin() * std::f32::consts::SQRT_2,
            )
        };
        let end = base_gain * loud;
        // A flat voice at its base gain steps exactly as it always did
        // (the User Volume slider); only a shaped voice ramps, so turning
        // loudness or EQ on never clicks.
        let shaped_gain = loud != 1.0 || mix.eq_db != [0.0; 3] || mix.denoise;
        let start = if shaped_gain || self.was_shaped {
            self.applied
        } else {
            end
        };
        // The duck ramps on its own curve within the frame.
        let duck_step = (self.duck - self.duck_from) / frame.len() as f32;
        let gain_step = (end - start) / frame.len() as f32;
        // Only a shaped voice can overshoot (EQ boost, loudness raise):
        // roll its peaks off softly instead of clipping them. A flat voice
        // at its base gain keeps the old summing and clamping exactly.
        let shaped = eq_on || loud != 1.0 || mix.denoise;
        for (index, (sample, pair)) in frame.iter_mut().zip(out.iter_mut()).enumerate() {
            let mut value = if sample.is_finite() { *sample } else { 0.0 };
            if eq_on {
                for band in &mut self.eq {
                    value = band.process(value);
                }
            }
            let gain =
                (start + gain_step * index as f32) * (self.duck_from + duck_step * index as f32);
            value *= gain;
            if shaped {
                value = crate::limiter::soft(value);
            }
            pair[0] += value * left;
            pair[1] += value * right;
        }
        self.applied = end;
        self.was_shaped = shaped_gain;
    }

    /// RNNoise, the same way the microphone path runs it (`settings.rs`):
    /// two 10 ms hops of 16-bit-scaled samples. Only ever built for a
    /// participant whose toggle is on.
    fn denoise(&mut self, frame: &mut Frame) {
        const HOP: usize = nnnoiseless::DenoiseState::FRAME_SIZE;
        let denoiser = self
            .denoiser
            .get_or_insert_with(nnnoiseless::DenoiseState::new);
        let mut input = [0.0f32; HOP];
        let mut output = [0.0f32; HOP];
        for hop in frame.as_chunks_mut::<HOP>().0 {
            for (scaled, sample) in input.iter_mut().zip(hop.iter()) {
                *scaled = if sample.is_finite() {
                    sample * 32_768.0
                } else {
                    0.0
                };
            }
            denoiser.process_frame(&mut output, &input);
            for (sample, denoised) in hop.iter_mut().zip(output.iter()) {
                *sample = crate::limiter::soft(denoised / 32_768.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(freq: f32, rms_db: f32, offset: usize) -> Frame {
        let amplitude = 10f32.powf(rms_db / 20.0) * std::f32::consts::SQRT_2;
        std::array::from_fn(|i| {
            amplitude * (2.0 * std::f32::consts::PI * freq * (offset + i) as f32 / 48_000.0).sin()
        })
    }
    fn rms_db(samples: &[f32]) -> f32 {
        let energy: f32 = samples.iter().map(|s| s * s).sum();
        10.0 * (energy / samples.len() as f32).max(1e-12).log10()
    }
    fn run(
        chain: &mut Chain,
        mix: UserReceiveMix,
        loudness: bool,
        frames: &[Frame],
    ) -> Vec<[f32; 2]> {
        let mut heard = Vec::new();
        for frame in frames {
            let mut frame = *frame;
            if !mix.denoise {
                chain.observe(rms_db(&frame), loudness);
            }
            chain.tick_duck(1.0);
            let mut out = [[0.0; 2]; 960];
            chain.mix_into(&mut frame, 960, &mut out, mix, loudness, 1.0);
            heard.extend(out);
        }
        heard
    }

    #[test]
    fn loudness_levels_voices_twelve_db_apart_without_pumping() {
        // Two steady voices 12 dB apart, with pauses between phrases.
        let mut levels = Vec::new();
        for (freq, level) in [(200.0, -14.0), (300.0, -26.0)] {
            let mut chain = Chain::new();
            let frames: Vec<Frame> = (0..300)
                .map(|n| {
                    if n % 25 >= 20 {
                        tone(freq, -70.0, n * 960) // a pause: must teach nothing
                    } else {
                        tone(freq, level, n * 960)
                    }
                })
                .collect();
            // Track the gain through the last two seconds: settled, and
            // the pauses must not make it breathe.
            let mut gains = Vec::new();
            let mut heard = Vec::new();
            for (n, frame) in frames.iter().enumerate() {
                let mut frame = *frame;
                chain.observe(rms_db(&frame), true);
                chain.tick_duck(1.0);
                let mut out = [[0.0; 2]; 960];
                chain.mix_into(
                    &mut frame,
                    960,
                    &mut out,
                    UserReceiveMix::default(),
                    true,
                    1.0,
                );
                if n >= 200 {
                    gains.push(chain.loudness_db());
                    if n % 25 < 20 {
                        heard.extend(out.iter().map(|pair| pair[0]));
                    }
                }
            }
            let spread = gains.iter().fold(f32::MIN, |a, g| a.max(*g))
                - gains.iter().fold(f32::MAX, |a, g| a.min(*g));
            assert!(
                spread < 0.5,
                "gain must not pump: spread {spread} dB at {level} dBFS"
            );
            levels.push(rms_db(&heard));
        }
        assert!(
            (levels[0] - levels[1]).abs() < 1.5,
            "12 dB apart in, level out: {levels:?}"
        );
        for level in levels {
            assert!((level - TARGET_DB).abs() < 2.0, "near the target: {level}");
        }
    }

    #[test]
    fn loudness_off_and_silence_change_nothing() {
        let mut chain = Chain::new();
        let frames: Vec<Frame> = (0..50).map(|n| tone(200.0, -40.0, n * 960)).collect();
        let heard = run(&mut chain, UserReceiveMix::default(), false, &frames);
        assert_eq!(chain.loudness_db(), 0.0);
        assert!((rms_db(&heard.iter().map(|p| p[0]).collect::<Vec<_>>()) + 40.0).abs() < 0.1);
        // Silence alone never raises the gain.
        let mut chain = Chain::new();
        for _ in 0..200 {
            chain.observe(-90.0, true);
        }
        assert_eq!(chain.loudness_db(), 0.0);
    }

    #[test]
    fn eq_moves_only_its_band_and_pan_moves_only_its_side() {
        let measure = |mix: UserReceiveMix, freq: f32| {
            let mut chain = Chain::new();
            let frames: Vec<Frame> = (0..100).map(|n| tone(freq, -20.0, n * 960)).collect();
            let heard = run(&mut chain, mix, false, &frames);
            // Skip the filter's first frames.
            let tail = &heard[heard.len() / 2..];
            (
                rms_db(&tail.iter().map(|p| p[0]).collect::<Vec<_>>()),
                rms_db(&tail.iter().map(|p| p[1]).collect::<Vec<_>>()),
            )
        };
        let flat = UserReceiveMix::default();
        // Bass +12 lifts 100 Hz by about that much and leaves 6 kHz alone.
        let bass = UserReceiveMix {
            eq_db: [12.0, 0.0, 0.0],
            ..flat
        };
        let (low_flat, _) = measure(flat, 100.0);
        let (low_bass, _) = measure(bass, 100.0);
        assert!(
            low_bass - low_flat > 9.0,
            "bass shelf: {low_flat} -> {low_bass}"
        );
        let (high_flat, _) = measure(flat, 6_000.0);
        let (high_bass, _) = measure(bass, 6_000.0);
        assert!(
            (high_bass - high_flat).abs() < 1.5,
            "bass leaves treble: {high_flat} -> {high_bass}"
        );
        // Mid -12 cuts 1 kHz; treble +12 lifts 8 kHz.
        let mid_cut = UserReceiveMix {
            eq_db: [0.0, -12.0, 0.0],
            ..flat
        };
        let (mid_flat, _) = measure(flat, 1_000.0);
        let (mid, _) = measure(mid_cut, 1_000.0);
        assert!(mid_flat - mid > 9.0, "mid peak: {mid_flat} -> {mid}");
        let treble = UserReceiveMix {
            eq_db: [0.0, 0.0, 12.0],
            ..flat
        };
        let (top_flat, _) = measure(flat, 8_000.0);
        let (top, _) = measure(treble, 8_000.0);
        assert!(top - top_flat > 9.0, "treble shelf: {top_flat} -> {top}");
        // Pan: hard left is silent on the right and +3 dB on the left;
        // centre is the old mix on both sides.
        let left = UserReceiveMix { pan: -1.0, ..flat };
        let (l, r) = measure(left, 300.0);
        assert!(r < -80.0, "hard left, right side silent: {r}");
        assert!((l - (-20.0 + 3.01)).abs() < 0.2, "constant power: {l}");
        let (l, r) = measure(flat, 300.0);
        assert!(
            (l + 20.0).abs() < 0.1 && (r + 20.0).abs() < 0.1,
            "centre unchanged: {l} {r}"
        );
        let right = UserReceiveMix { pan: 1.0, ..flat };
        let (l, r) = measure(right, 300.0);
        assert!(
            l < -80.0 && (r - (-20.0 + 3.01)).abs() < 0.2,
            "hard right: {l} {r}"
        );
    }

    #[test]
    fn duck_falls_smoothly_and_recovers() {
        let mut chain = Chain::new();
        let mut gains = Vec::new();
        for _ in 0..50 {
            chain.tick_duck(DUCK_GAIN);
            gains.push(chain.duck_gain());
        }
        // No step: every frame moves only part of the way.
        let mut previous = 1.0;
        for gain in &gains {
            assert!(
                *gain <= previous && previous - gain < 0.2,
                "smooth attack: {previous} -> {gain}"
            );
            previous = *gain;
        }
        assert!(
            (chain.duck_gain() - DUCK_GAIN).abs() < 0.01,
            "ducked to -12 dB"
        );
        // Release is slower than the attack, and lands back at unity.
        let mut frames = 0;
        while chain.duck_gain() < 0.99 && frames < 500 {
            chain.tick_duck(1.0);
            frames += 1;
        }
        assert!(frames > 50, "release takes its time: {frames} frames");
        assert!(chain.duck_gain() > 0.99);
    }

    #[test]
    fn denoise_cuts_steady_noise_and_only_when_asked() {
        // Fresh white noise each frame, like a fan: RNNoise takes most of
        // it out. The same voice undenoised passes through untouched.
        // A fan: steady, mostly low, fresh every frame.
        let mut last = 0.0f32;
        let mut noise = |seed: &mut u32| -> Frame {
            std::array::from_fn(|_| {
                *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let white = 0.6 * ((*seed >> 8) as f32 / 8_388_608.0 - 1.0);
                last += 0.08 * (white - last);
                last
            })
        };
        let mut level = |denoise: bool| {
            let mut chain = Chain::new();
            let mut seed = 7;
            let frames: Vec<Frame> = (0..200).map(|_| noise(&mut seed)).collect();
            let heard = run(
                &mut chain,
                UserReceiveMix {
                    denoise,
                    ..Default::default()
                },
                false,
                &frames,
            );
            assert_eq!(chain.denoiser.is_some(), denoise);
            let tail = &heard[heard.len() / 2..];
            rms_db(&tail.iter().map(|p| p[0]).collect::<Vec<_>>())
        };
        let (dry, clean) = (level(false), level(true));
        assert!(dry - clean > 8.0, "noise cut: {dry} -> {clean} dBFS");
    }

    #[test]
    fn loudness_does_not_pump_across_phrases_and_pauses() {
        // Speech-like: loud syllables, quieter syllables, then a pause,
        // repeating. The gain may drift toward the voice's level but must
        // not breathe with the phrase shape once settled.
        let mut chain = Chain::new();
        let mut gains = Vec::new();
        for n in 0..600 {
            let level = match n % 50 {
                0..=19 => -30.0,
                20..=34 => -38.0,
                _ => -70.0,
            };
            let mut frame = tone(220.0, level, n * 960);
            chain.observe(rms_db(&frame), true);
            chain.tick_duck(1.0);
            let mut out = [[0.0; 2]; 960];
            chain.mix_into(
                &mut frame,
                960,
                &mut out,
                UserReceiveMix::default(),
                true,
                1.0,
            );
            if n >= 400 {
                gains.push(chain.loudness_db());
            }
        }
        let spread = gains.iter().fold(f32::MIN, |a, g| a.max(*g))
            - gains.iter().fold(f32::MAX, |a, g| a.min(*g));
        assert!(
            spread < 1.0,
            "phrase shape must not pump the gain: spread {spread} dB"
        );
        assert!(
            chain.loudness_db() > 4.0,
            "a quiet voice is still raised: {}",
            chain.loudness_db()
        );
    }

    #[test]
    fn turning_shaping_off_ramps_back_instead_of_stepping() {
        // Loudness has raised this voice by 12 dB; switching it off must
        // glide back to the base gain over the frame, not step in one
        // sample (a click mid-word).
        let mut chain = Chain::new();
        chain.loudness_db = 12.0;
        let mut frame = [0.01; 960];
        chain.tick_duck(1.0);
        let mut out = [[0.0; 2]; 960];
        chain.mix_into(
            &mut frame,
            960,
            &mut out,
            UserReceiveMix::default(),
            true,
            1.0,
        );
        assert!(out[959][0] > 0.035, "raised while on: {}", out[959][0]);
        let mut frame = [0.01; 960];
        chain.tick_duck(1.0);
        let mut out = [[0.0; 2]; 960];
        chain.mix_into(
            &mut frame,
            960,
            &mut out,
            UserReceiveMix::default(),
            false,
            1.0,
        );
        assert!(
            out[0][0] > 0.03,
            "starts from the raised gain: {}",
            out[0][0]
        );
        assert!(
            (out[959][0] - 0.01).abs() < 0.001,
            "lands on the base gain by the frame's end: {}",
            out[959][0]
        );
        let step = out
            .windows(2)
            .map(|w| (w[1][0] - w[0][0]).abs())
            .fold(0.0, f32::max);
        assert!(step < 0.001, "no one-sample step at the switch: {step}");
    }

    #[test]
    fn choices_are_sanitised_and_default_is_default() {
        assert!(ReceiveMix::default().is_default());
        let mix = ReceiveMix {
            loudness: false,
            smart: false,
            focus: Some(0),
            users: vec![
                (
                    0,
                    UserReceiveMix {
                        pan: 1.0,
                        ..Default::default()
                    },
                ),
                (
                    5,
                    UserReceiveMix {
                        eq_db: [99.0, f32::NAN, -99.0],
                        pan: 7.0,
                        denoise: false,
                    },
                ),
                (
                    5,
                    UserReceiveMix {
                        pan: -1.0,
                        ..Default::default()
                    },
                ),
            ],
        }
        .sane();
        assert_eq!(mix.focus, None);
        assert_eq!(mix.users.len(), 1);
        assert_eq!(mix.user(5).eq_db, [12.0, 0.0, -12.0]);
        assert_eq!(mix.user(5).pan, 1.0);
        assert_eq!(mix.user(9), UserReceiveMix::default());
        assert!(!mix.is_default());
    }

    /// CPU cost of the full receive chain (denoise + EQ + loudness + pan),
    /// per participant: `cargo test -p voice --release -- --ignored
    /// --nocapture receive_chain_cost`.
    #[test]
    #[ignore]
    fn receive_chain_cost() {
        let mix = UserReceiveMix {
            eq_db: [6.0, -3.0, 6.0],
            pan: 0.5,
            denoise: true,
        };
        let mut chain = Chain::new();
        let mut seed = 3u32;
        let frames: Vec<Frame> = (0..500)
            .map(|n| {
                let mut frame = tone(220.0, -24.0, n * 960);
                for sample in &mut frame {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    *sample += 0.05 * ((seed >> 8) as f32 / 8_388_608.0 - 1.0);
                }
                frame
            })
            .collect();
        let start = std::time::Instant::now();
        let mut sink = 0.0;
        for _ in 0..20 {
            for frame in &frames {
                let mut frame = *frame;
                chain.tick_duck(DUCK_GAIN);
                let mut out = [[0.0; 2]; 960];
                chain.mix_into(&mut frame, 960, &mut out, mix, true, 1.0);
                sink += out[479][0];
            }
        }
        let per_frame = start.elapsed() / (20 * 500);
        println!(
            "receive chain (denoise+EQ+loudness+pan): {per_frame:?} per 20 ms frame = {:.2}% of one core per participant (sink {sink})",
            per_frame.as_secs_f64() / 0.02 * 100.0
        );
    }
}
