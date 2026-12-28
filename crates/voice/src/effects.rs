//! Microphone effects at 48 kHz. Everything runs sample by sample on the
//! audio worker. Only pitch shifting needs to delay the dry signal.
//!
//! `style` selects one extra texture (demon, underwater, ...) on top of the
//! EQ/pitch/echo/robot/radio controls. Style 0 is exactly the original
//! chain, so the older presets keep their sound bit for bit. Every texture
//! is O(1) per sample over fixed-size buffers allocated once when the
//! preset changes; `process` itself never allocates.

use crate::Frame;
use std::sync::atomic::{AtomicU64, Ordering};

// Texture ids. The rencord VoiceEffects plugin mirrors these numbers in
// its preset table; the two must stay in step.
pub(crate) const STYLE_NONE: u8 = 0;
pub(crate) const STYLE_DEMON: u8 = 1;
pub(crate) const STYLE_UNDERWATER: u8 = 2;
pub(crate) const STYLE_MEGAPHONE: u8 = 3;
pub(crate) const STYLE_WHISPER: u8 = 4;
pub(crate) const STYLE_STADIUM: u8 = 5;
pub(crate) const STYLE_TELEPHONE: u8 = 6;
pub(crate) const STYLE_GHOST: u8 = 7;
pub(crate) const STYLE_HARMONY: u8 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct VoiceEffects {
    pub eq: [i8; 3],
    pub pitch: i8,
    pub echo: u8,
    pub robot: bool,
    pub radio: bool,
    pub style: u8,
}

// A single load gives the worker a consistent preset, with no lock. The
// style rides in the byte that used to be padding, so old presets encode
// to the same key as before.
static CURRENT: AtomicU64 = AtomicU64::new(0);

/// Tests that set the global preset (or assert a dry frame through a gate)
/// serialise on this, so a preset cannot leak into a parallel test.
#[cfg(test)]
pub(crate) static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn encode(effects: VoiceEffects) -> u64 {
    let [a, b, c] = effects.eq;
    u64::from_le_bytes([
        a as u8,
        b as u8,
        c as u8,
        effects.pitch as u8,
        effects.echo,
        effects.robot as u8,
        effects.radio as u8,
        effects.style,
    ])
}

fn decode(key: u64) -> VoiceEffects {
    let [a, b, c, pitch, echo, robot, radio, style] = key.to_le_bytes();
    VoiceEffects {
        eq: [a as i8, b as i8, c as i8],
        pitch: pitch as i8,
        echo,
        robot: robot != 0,
        radio: radio != 0,
        style,
    }
}

pub fn set_voice_effects(effects: VoiceEffects) {
    CURRENT.store(encode(effects), Ordering::Relaxed);
}

#[derive(Default)]
pub(crate) struct Processor {
    key: u64,
    filter: Option<Filter>,
}

impl Processor {
    pub fn reset(&mut self) {
        if self.key != 0 {
            *self = Self::default();
        }
    }

    pub fn apply(&mut self, lead: &mut [Frame], frame: &mut Frame) {
        let key = CURRENT.load(Ordering::Relaxed);
        if self.key != key {
            self.key = key;
            self.filter = (key != 0).then(|| Filter::new(decode(key)));
        }
        if let Some(filter) = &mut self.filter {
            for sample in lead.as_flattened_mut().iter_mut().chain(frame) {
                *sample = filter.process(*sample);
            }
        }
    }
}

struct Filter {
    gains: [f32; 3],
    low: f32,
    high: f32,
    shift: Option<Shift>,
    echo: Vec<f32>,
    depth: f32,
    cursor: usize,
    robot: bool,
    phase: f32,
    radio: bool,
    style: u8,
    // Narrow band (megaphone/telephone): replaces the EQ sum like radio.
    band_low: f32,
    band_high: f32,
    band: Option<(f32, f32)>, // one-pole alphas for the band edges
    // tanh drive (demon/megaphone/telephone); 0 = off.
    drive: f32,
    // Two cascaded one-pole lowpasses (underwater); alpha 0 = off.
    muffle: [f32; 2],
    muffle_alpha: f32,
    // Modulated delay: chorus, or flanger when short with feedback.
    chorus: Vec<f32>,
    chorus_cursor: usize,
    chorus_phase: f32,
    chorus_rate: f32, // cycles per sample
    chorus_base: f32, // centre delay in samples
    chorus_depth: f32,
    chorus_mix: f32,
    chorus_feedback: f32,
    // Multi-tap echoes (stadium/ghost) over one fixed circular buffer.
    taps: Vec<f32>,
    taps_cursor: usize,
    tap_gains: [(usize, f32); 3],
    tap_feedback: f32,
    // Harmony: dry plus pitch-shifted voices a major third and a perfect
    // fifth up; None for every other style, so their samples are untouched.
    harmony: Option<Harmony>,
    // Whisper: envelope-driven breath noise plus the unvoiced top end.
    whisper_env: f32,
    whisper_low: f32,
    noise: u32,
}

impl Filter {
    fn new(options: VoiceEffects) -> Self {
        // chorus = (base, depth, rate_hz, mix, feedback) in samples/Hz.
        type Chorus = (f32, f32, f32, f32, f32);
        type Taps = [(usize, f32); 3];
        let (band, drive, muffle_alpha, chorus, tap_gains, tap_feedback): (
            Option<(f32, f32)>,
            f32,
            f32,
            Option<Chorus>,
            Option<Taps>,
            f32,
        ) = match options.style {
            // Growl: hard drive plus a slow resonant flanger sweep.
            STYLE_DEMON => (
                None,
                2.5,
                0.0,
                Some((96.0, 72.0, 0.25, 0.35, 0.35)),
                None,
                0.0,
            ),
            // Muffled top end with a slow, deep chorus wobble.
            STYLE_UNDERWATER => (
                None,
                0.0,
                0.0816,
                Some((480.0, 240.0, 0.4, 0.45, 0.0)),
                None,
                0.0,
            ),
            // 500 Hz-2.8 kHz band pushed hard into tanh.
            STYLE_MEGAPHONE => (Some((0.0635, 0.307)), 5.0, 0.0, None, None, 0.0),
            STYLE_WHISPER => (None, 0.0, 0.0, None, None, 0.0),
            // Reflections at 100/180/300 ms, lightly recirculated.
            STYLE_STADIUM => (
                None,
                0.0,
                0.0,
                None,
                Some([(4800, 0.35), (8640, 0.25), (14400, 0.18)]),
                0.25,
            ),
            // Tighter 400 Hz-2.6 kHz band, only lightly driven.
            STYLE_TELEPHONE => (Some((0.0510, 0.288)), 1.8, 0.0, None, None, 0.0),
            // Chorus over short 50/100/170 ms reflections.
            STYLE_GHOST => (
                None,
                0.0,
                0.0,
                Some((360.0, 180.0, 0.6, 0.4, 0.0)),
                Some([(2400, 0.28), (4800, 0.20), (8160, 0.14)]),
                0.2,
            ),
            // Unknown ids (newer settings on an older build) stay dry.
            _ => (None, 0.0, 0.0, None, None, 0.0),
        };
        Self {
            gains: options
                .eq
                .map(|db| 10.0f32.powf(f32::from(db.clamp(-12, 12)) / 20.0)),
            low: 0.0,
            high: 0.0,
            shift: (options.pitch != 0).then(|| Shift::new(options.pitch)),
            echo: if options.echo == 0 {
                Vec::new()
            } else {
                vec![0.0; 7200]
            },
            depth: f32::from(options.echo.min(100)) * 0.006,
            cursor: 0,
            robot: options.robot,
            phase: 0.0,
            radio: options.radio,
            style: options.style,
            band_low: 0.0,
            band_high: 0.0,
            band,
            drive,
            muffle: [0.0; 2],
            muffle_alpha,
            chorus: if chorus.is_some() {
                vec![0.0; 1024]
            } else {
                Vec::new()
            },
            chorus_cursor: 0,
            chorus_phase: 0.0,
            chorus_rate: chorus.map_or(0.0, |c| c.2 / 48_000.0),
            chorus_base: chorus.map_or(0.0, |c| c.0),
            chorus_depth: chorus.map_or(0.0, |c| c.1),
            chorus_mix: chorus.map_or(0.0, |c| c.3),
            chorus_feedback: chorus.map_or(0.0, |c| c.4),
            taps: if tap_gains.is_some() {
                vec![0.0; 16384]
            } else {
                Vec::new()
            },
            taps_cursor: 0,
            tap_gains: tap_gains.unwrap_or([(0, 0.0); 3]),
            tap_feedback,
            harmony: (options.style == STYLE_HARMONY).then(Harmony::new),
            whisper_env: 0.0,
            whisper_low: 0.0,
            noise: 0x2545_F491,
        }
    }

    fn process(&mut self, x: f32) -> f32 {
        let x = if x.is_finite() {
            x.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        // Complementary bands at 250 Hz and 3.4 kHz. At unity they sum to x.
        self.low += 0.0322 * (x - self.low);
        self.high += 0.3592 * (x - self.high);
        let mid = self.high - self.low;
        let mut y = if self.radio {
            (mid * self.gains[1] * 4.0).tanh() * 0.7
        } else if let Some((low_alpha, high_alpha)) = self.band {
            self.band_low += low_alpha * (x - self.band_low);
            self.band_high += high_alpha * (x - self.band_high);
            (self.band_high - self.band_low) * self.gains[1] * 2.0
        } else {
            self.low * self.gains[0] + mid * self.gains[1] + (x - self.high) * self.gains[2]
        };
        if let Some(shift) = &mut self.shift {
            y = shift.next(y);
        }
        if let Some(harmony) = &mut self.harmony {
            y = harmony.next(y);
        }
        if self.robot {
            y *= (self.phase * std::f32::consts::TAU).sin();
            self.phase = (self.phase + 55.0 / 48_000.0).fract();
        }
        if self.style == STYLE_WHISPER {
            // Breath noise follows the voice envelope (silence stays
            // silent); the highpassed residue keeps consonants readable.
            let level = y.abs();
            let coeff = if level > self.whisper_env {
                0.01
            } else {
                0.0008
            };
            self.whisper_env += coeff * (level - self.whisper_env);
            self.whisper_low += 0.145 * (y - self.whisper_low);
            self.noise = self
                .noise
                .wrapping_mul(1_664_525)
                .wrapping_add(1_013_904_223);
            let breath = ((self.noise >> 9) as f32 / 8_388_608.0) - 1.0;
            y = breath * self.whisper_env * 0.9 + (y - self.whisper_low) * 0.6;
        }
        if self.drive > 0.0 {
            y = (y * self.drive).tanh() * 0.8;
        }
        if self.muffle_alpha > 0.0 {
            self.muffle[0] += self.muffle_alpha * (y - self.muffle[0]);
            self.muffle[1] += self.muffle_alpha * (self.muffle[0] - self.muffle[1]);
            y = self.muffle[1] * 1.4;
        }
        if !self.chorus.is_empty() {
            let delay = self.chorus_base
                + self.chorus_depth * (self.chorus_phase * std::f32::consts::TAU).sin();
            self.chorus_phase = (self.chorus_phase + self.chorus_rate).fract();
            let whole = delay as usize;
            let frac = delay.fract();
            let i = self.chorus_cursor.wrapping_sub(whole) & 1023;
            let a = self.chorus[i];
            let delayed = a + (self.chorus[i.wrapping_sub(1) & 1023] - a) * frac;
            self.chorus[self.chorus_cursor] = y + self.chorus_feedback * delayed;
            self.chorus_cursor = (self.chorus_cursor + 1) & 1023;
            y += self.chorus_mix * delayed;
        }
        if !self.echo.is_empty() {
            let delayed = self.echo[self.cursor];
            self.echo[self.cursor] = y + 0.3 * delayed;
            self.cursor = (self.cursor + 1) % self.echo.len();
            y += self.depth * delayed;
        }
        if !self.taps.is_empty() {
            let mut reflected = 0.0;
            for (tap, gain) in self.tap_gains {
                reflected += gain * self.taps[self.taps_cursor.wrapping_sub(tap) & 16383];
            }
            self.taps[self.taps_cursor] = y + self.tap_feedback * reflected;
            self.taps_cursor = (self.taps_cursor + 1) & 16383;
            y += reflected;
        }
        crate::limiter::soft(y)
    }
}

// A real-time harmonizer: the dry voice, delayed to the pitch shifters'
// average lag so the three voices land together, mixed with copies shifted
// +4 semitones (major third) and +7 (perfect fifth). Fixed buffers, O(1)
// per sample, no allocation after construction. The dry voice stays the
// loudest; the two harmony voices sit under it.
struct Harmony {
    third: HarmonyShift,
    fifth: HarmonyShift,
    dry: Vec<f32>,
    cursor: usize,
}

impl Harmony {
    // Half of the shifters' 1024-sample sweep: their mean delay.
    const DRY_DELAY: usize = 104;
    fn new() -> Self {
        Self {
            third: HarmonyShift::new(4),
            fifth: HarmonyShift::new(7),
            dry: vec![0.0; 1024],
            cursor: 0,
        }
    }
    fn next(&mut self, x: f32) -> f32 {
        let dry = self.dry[self.cursor.wrapping_sub(Self::DRY_DELAY) & 1023];
        self.dry[self.cursor] = x;
        self.cursor = (self.cursor + 1) & 1023;
        // The shifters keep only about a third of a sustained tone's
        // power (crossfade loss), so the voices are gained up to sit
        // audibly under the dry voice rather than vanish beneath it.
        0.65 * dry + 0.52 * self.third.next(x) + 0.52 * self.fifth.next(x)
    }
}

// The harmony voices' pitch shifter. The plain two-head crossfade in
// `Shift` partly cancels a sustained tone (the heads read it half a period
// apart), which is fine for a whole-voice pitch change but thins a harmony
// voice out. Four read heads a quarter cycle apart under raised-cosine
// weights (which sum to a constant, each head wrapping only at zero weight)
// keep the shifted tone's level steady.
struct HarmonyShift {
    samples: Vec<f32>,
    cursor: usize,
    phase: f32,
    step: f32,
}

impl HarmonyShift {
    const SWEEP: f32 = 1024.0;
    fn new(semitones: i8) -> Self {
        let ratio = 2.0f32.powf(f32::from(semitones) / 12.0);
        Self {
            samples: vec![0.0; 2048],
            cursor: 0,
            phase: 0.0,
            step: (1.0 - ratio) / Self::SWEEP,
        }
    }
    fn read(&self, phase: f32) -> f32 {
        let delay = phase * Self::SWEEP;
        let i = self.cursor.wrapping_sub(delay as usize) & 2047;
        let a = self.samples[i];
        a + (self.samples[i.wrapping_sub(1) & 2047] - a) * delay.fract()
    }
    fn next(&mut self, x: f32) -> f32 {
        self.samples[self.cursor] = x;
        // sin^2(pi*(phase + i/4)) for i in 0..4, via one sin_cos; sum is 2.
        let (sin, cos) = (self.phase * std::f32::consts::TAU).sin_cos();
        let weights = [
            (1.0 - cos) * 0.5,
            (1.0 + sin) * 0.5,
            (1.0 + cos) * 0.5,
            (1.0 - sin) * 0.5,
        ];
        let mut y = 0.0;
        for (i, weight) in weights.iter().enumerate() {
            y += weight * self.read((self.phase + 0.25 * i as f32).fract());
        }
        self.phase = (self.phase + self.step).rem_euclid(1.0);
        self.cursor = (self.cursor + 1) & 2047;
        y * 0.5
    }
}

// Two fractional read heads crossfade half a cycle apart, so each wraps
// only at zero weight. A 32 ms sweep keeps the pitch delay bounded.
struct Shift {
    samples: Vec<f32>,
    cursor: usize,
    phase: f32,
    step: f32,
}

impl Shift {
    const SWEEP: f32 = 1536.0;
    fn new(semitones: i8) -> Self {
        let ratio = 2.0f32.powf(f32::from(semitones.clamp(-12, 12)) / 12.0);
        Self {
            samples: vec![0.0; 2048],
            cursor: 0,
            phase: 0.0,
            step: (1.0 - ratio) / Self::SWEEP,
        }
    }
    fn read(&self, phase: f32) -> f32 {
        let delay = phase * Self::SWEEP;
        let i = self.cursor.wrapping_sub(delay as usize) & 2047;
        let a = self.samples[i];
        a + (self.samples[i.wrapping_sub(1) & 2047] - a) * delay.fract()
    }
    fn next(&mut self, x: f32) -> f32 {
        self.samples[self.cursor] = x;
        let weight = 1.0 - (2.0 * self.phase - 1.0).abs();
        let y =
            self.read(self.phase) * weight + self.read((self.phase + 0.5).fract()) * (1.0 - weight);
        self.phase = (self.phase + self.step).rem_euclid(1.0);
        self.cursor = (self.cursor + 1) & 2047;
        y
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(freq: f32, amp: f32, n: usize) -> Vec<f32> {
        (0..n)
            .map(|i| amp * (std::f32::consts::TAU * freq * i as f32 / 48_000.0).sin())
            .collect()
    }

    fn run(options: VoiceEffects, input: &[f32]) -> Vec<f32> {
        let mut f = Filter::new(options);
        input.iter().map(|&x| f.process(x)).collect()
    }

    fn rms(samples: &[f32]) -> f32 {
        (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
    }

    #[test]
    fn echo_has_an_immediate_dry_signal_and_a_quieter_repeat() {
        let mut f = Filter::new(VoiceEffects {
            echo: 50,
            ..Default::default()
        });
        assert!((f.process(0.5) - 0.5).abs() < 0.001);
        for _ in 1..7200 {
            assert!(f.process(0.0).abs() < 0.001);
        }
        assert!((f.process(0.0) - 0.15).abs() < 0.001);
    }

    #[test]
    fn pitch_moves_a_tone_up_and_down_an_octave() {
        for (pitch, expected) in [(12, 1000), (-12, 250)] {
            let mut shift = Shift::new(pitch);
            let mut previous = 0.0;
            let mut count = 0i32;
            for n in 0..50_400 {
                let y = shift.next((std::f32::consts::TAU * n as f32 / 96.0).sin());
                if n >= 2400 && previous <= 0.0 && y > 0.0 {
                    count += 1;
                }
                previous = y;
            }
            assert!((count - expected).abs() <= 2, "{count}");
        }
    }

    #[test]
    fn loud_effects_stay_finite() {
        let mut f = Filter::new(VoiceEffects {
            eq: [12; 3],
            pitch: 5,
            echo: 100,
            robot: true,
            radio: true,
            style: STYLE_NONE,
        });
        for n in 0..24_000 {
            let y = f.process(if n == 0 { f32::NAN } else { (n as f32).sin() });
            assert!(y.abs() <= 1.0);
        }
    }

    #[test]
    fn encode_decode_roundtrips_every_field_including_style() {
        let options = VoiceEffects {
            eq: [-12, 0, 12],
            pitch: -7,
            echo: 100,
            robot: true,
            radio: false,
            style: STYLE_GHOST,
        };
        assert_eq!(decode(encode(options)), options);
        // Old presets (style 0) keep their previous key, byte for byte.
        assert_eq!(encode(VoiceEffects::default()), 0);
        assert_eq!(
            encode(VoiceEffects {
                pitch: -4,
                ..Default::default()
            })
            .to_le_bytes()[7],
            0
        );
    }

    #[test]
    fn style_none_at_unity_is_the_dry_signal() {
        let input = tone(440.0, 0.5, 4800);
        let output = run(VoiceEffects::default(), &input);
        for (x, y) in input.iter().zip(&output) {
            assert!((y - x).abs() < 1e-5, "{x} -> {y}");
        }
    }

    #[test]
    fn every_style_changes_the_signal_with_bounded_energy() {
        let input = tone(220.0, 0.5, 48_000);
        for style in STYLE_DEMON..=STYLE_HARMONY {
            let output = run(
                VoiceEffects {
                    style,
                    ..Default::default()
                },
                &input,
            );
            assert!(
                output.iter().all(|y| y.is_finite() && y.abs() <= 1.0),
                "style {style}"
            );
            // Skip the first half second while delays and envelopes fill.
            let level = rms(&output[24_000..]);
            assert!((0.02..0.75).contains(&level), "style {style} rms {level}");
            let dry_diff: Vec<f32> = output[24_000..]
                .iter()
                .zip(&input[24_000..])
                .map(|(y, x)| y - x)
                .collect();
            assert!(
                rms(&dry_diff) > 0.01,
                "style {style} barely differs from dry"
            );
        }
    }

    #[test]
    fn silence_stays_silent_and_unknown_styles_stay_dry() {
        for style in [
            STYLE_DEMON,
            STYLE_UNDERWATER,
            STYLE_MEGAPHONE,
            STYLE_WHISPER,
            STYLE_STADIUM,
            STYLE_TELEPHONE,
            STYLE_GHOST,
            STYLE_HARMONY,
            200,
        ] {
            let output = run(
                VoiceEffects {
                    style,
                    ..Default::default()
                },
                &vec![0.0; 4800],
            );
            assert!(output.iter().all(|&y| y == 0.0), "style {style}");
        }
        let input = tone(440.0, 0.5, 4800);
        let output = run(
            VoiceEffects {
                style: 200,
                ..Default::default()
            },
            &input,
        );
        assert!(output.iter().zip(&input).all(|(y, x)| (y - x).abs() < 1e-5));
    }

    #[test]
    fn underwater_muffles_highs_and_telephone_cuts_lows() {
        let high = tone(8000.0, 0.5, 24_000);
        let wet = run(
            VoiceEffects {
                style: STYLE_UNDERWATER,
                ..Default::default()
            },
            &high,
        );
        assert!(
            rms(&wet[12_000..]) < 0.3 * rms(&high[12_000..]),
            "{}",
            rms(&wet[12_000..])
        );

        let low = run(
            VoiceEffects {
                style: STYLE_TELEPHONE,
                ..Default::default()
            },
            &tone(100.0, 0.5, 24_000),
        );
        let mid = run(
            VoiceEffects {
                style: STYLE_TELEPHONE,
                ..Default::default()
            },
            &tone(1000.0, 0.5, 24_000),
        );
        assert!(
            rms(&low[12_000..]) < 0.5 * rms(&mid[12_000..]),
            "low {} mid {}",
            rms(&low[12_000..]),
            rms(&mid[12_000..])
        );
    }

    #[test]
    fn megaphone_drive_flattens_the_crest_factor() {
        let input = tone(440.0, 0.8, 24_000);
        let output = run(
            VoiceEffects {
                style: STYLE_MEGAPHONE,
                ..Default::default()
            },
            &input,
        );
        let tail = &output[12_000..];
        let peak = tail.iter().fold(0.0f32, |m, y| m.max(y.abs()));
        // A clean sine crests at 1.414; tanh drive pulls it well under.
        assert!(peak / rms(tail) < 1.3, "crest {}", peak / rms(tail));
    }

    #[test]
    fn whisper_is_broadband_noise_gated_by_the_envelope() {
        let input = tone(220.0, 0.5, 48_000);
        let output = run(
            VoiceEffects {
                style: STYLE_WHISPER,
                ..Default::default()
            },
            &input,
        );
        let diff = |s: &[f32]| rms(&s.windows(2).map(|w| w[1] - w[0]).collect::<Vec<_>>());
        assert!(
            diff(&output[24_000..]) > 3.0 * diff(&input[24_000..]),
            "out {} in {}",
            diff(&output[24_000..]),
            diff(&input[24_000..])
        );
        // Once the voice stops, the breath noise stops with it.
        let mut f = Filter::new(VoiceEffects {
            style: STYLE_WHISPER,
            ..Default::default()
        });
        for &x in &input {
            f.process(x);
        }
        let tail: Vec<f32> = (0..48_000).map(|_| f.process(0.0)).collect();
        assert!(
            rms(&tail[24_000..]) < 0.005,
            "tail {}",
            rms(&tail[24_000..])
        );
    }

    #[test]
    fn stadium_and_ghost_reflect_an_impulse_at_their_taps() {
        for (style, tap) in [(STYLE_STADIUM, 4800), (STYLE_GHOST, 2400)] {
            let mut input = vec![0.0; 20_000];
            input[0] = 0.8;
            let output = run(
                VoiceEffects {
                    style,
                    ..Default::default()
                },
                &input,
            );
            // Past the ghost chorus delay (<=540 samples), before tap one.
            let before = output[700..tap - 100]
                .iter()
                .fold(0.0f32, |m, y| m.max(y.abs()));
            let at_tap = output[tap - 100..tap + 100]
                .iter()
                .fold(0.0f32, |m, y| m.max(y.abs()));
            assert!(before < 0.01, "style {style} leaked early: {before}");
            assert!(at_tap > 0.1, "style {style} no reflection: {at_tap}");
            // Recirculation decays instead of building up.
            assert!(rms(&output[15_000..]) < rms(&output[tap..tap + 5000]));
        }
    }

    #[test]
    fn every_style_survives_nan_and_full_scale_input() {
        for style in STYLE_DEMON..=STYLE_HARMONY {
            let mut f = Filter::new(VoiceEffects {
                eq: [12; 3],
                pitch: 5,
                echo: 100,
                robot: true,
                radio: true,
                style,
            });
            for n in 0..24_000 {
                let x = match n {
                    0 => f32::NAN,
                    1 => f32::INFINITY,
                    _ => (n as f32).sin(),
                };
                let y = f.process(x);
                assert!(
                    y.is_finite() && y.abs() <= 1.0,
                    "style {style} sample {n}: {y}"
                );
            }
        }
    }

    #[test]
    fn older_presets_stay_deterministic_bounded_and_in_range() {
        // Portable replacement for golden sample hashes: exact f32 output
        // differs between platforms (libm, FMA), so pin the properties that
        // must hold everywhere instead. RMS ranges were measured from the
        // current chain over this input and allow +-20% for platform drift;
        // a preset silently changing character moves RMS far past that.
        let input: Vec<f32> = (0..9600)
            .map(|i| {
                let t = i as f32 / 48_000.0;
                0.4 * (std::f32::consts::TAU * 220.0 * t).sin()
                    + 0.2 * (std::f32::consts::TAU * 553.0 * t).sin()
            })
            .collect();
        for (options, rms_lo, rms_hi) in [
            (VoiceEffects::default(), 0.25, 0.38),
            (
                VoiceEffects {
                    eq: [4, 0, -2],
                    pitch: -4,
                    ..Default::default()
                },
                0.20,
                0.29,
            ),
            (
                VoiceEffects {
                    eq: [5, 0, -3],
                    pitch: -7,
                    echo: 12,
                    style: STYLE_DEMON,
                    ..Default::default()
                },
                0.31,
                0.46,
            ),
            (
                VoiceEffects {
                    eq: [-2, 0, 2],
                    pitch: 3,
                    echo: 20,
                    style: STYLE_GHOST,
                    ..Default::default()
                },
                0.16,
                0.24,
            ),
            (
                VoiceEffects {
                    robot: true,
                    echo: 18,
                    ..Default::default()
                },
                0.18,
                0.27,
            ),
            (
                VoiceEffects {
                    radio: true,
                    ..Default::default()
                },
                0.33,
                0.50,
            ),
        ] {
            let out = run(options, &input);
            // Deterministic on the same platform: two runs, bit for bit.
            assert_eq!(out, run(options, &input), "{options:?} not deterministic");
            assert!(
                out.iter().all(|y| y.is_finite() && y.abs() <= 1.0),
                "{options:?} escaped bounds"
            );
            let level = rms(&out);
            assert!(
                (rms_lo..=rms_hi).contains(&level),
                "{options:?} rms {level} outside {rms_lo}..={rms_hi}"
            );
        }
        // The dry default is the input itself, and radio keeps the voice
        // recognisable: correlation with the input stays high for both,
        // which a harmonizer leak into old presets would break.
        for options in [
            VoiceEffects::default(),
            VoiceEffects {
                radio: true,
                ..Default::default()
            },
        ] {
            let out = run(options, &input);
            let dot: f32 = out.iter().zip(&input).map(|(a, b)| a * b).sum();
            let corr = dot
                / (out.iter().map(|s| s * s).sum::<f32>().sqrt()
                    * input.iter().map(|s| s * s).sum::<f32>().sqrt());
            assert!(corr > 0.6, "{options:?} corr {corr}");
        }
    }

    /// Amplitude of `freq` in `samples` (Goertzel), for interval checks.
    fn amplitude(samples: &[f32], freq: f32) -> f32 {
        let w = std::f32::consts::TAU * freq / 48_000.0;
        let coeff = 2.0 * w.cos();
        let (mut s1, mut s2) = (0.0f32, 0.0f32);
        for &x in samples {
            let s0 = x + coeff * s1 - s2;
            s2 = s1;
            s1 = s0;
        }
        let power = s1 * s1 + s2 * s2 - coeff * s1 * s2;
        2.0 * power.max(0.0).sqrt() / samples.len() as f32
    }

    /// Power in `[lo, hi)` Hz: Goertzel amplitudes on the 2 Hz bin grid of
    /// a 24000-sample tail, summed as power. The pitch shifters spread a
    /// sustained tone into crossfade sidebands tens of Hz wide, so an
    /// interval is measured by its whole band, not one bin.
    fn band_power(samples: &[f32], lo: f32, hi: f32) -> f32 {
        let mut power = 0.0;
        let mut f = lo;
        while f < hi {
            let a = amplitude(samples, f);
            power += a * a * 0.5;
            f += 2.0;
        }
        power
    }

    #[test]
    fn harmony_adds_a_major_third_and_a_perfect_fifth_under_the_dry_voice() {
        let input = tone(220.0, 0.5, 48_000);
        let output = run(
            VoiceEffects {
                style: STYLE_HARMONY,
                ..Default::default()
            },
            &input,
        );
        let tail = &output[24_000..];
        // Bands split at the geometric midpoints between the intervals:
        // dry 220, third +4 semitones, fifth +7.
        let at = |semitones: f32| 220.0 * 2.0f32.powf(semitones / 12.0);
        let dry = band_power(tail, at(-2.0), at(2.0));
        let third = band_power(tail, at(2.0), at(5.5));
        let fifth = band_power(tail, at(5.5), at(9.0));
        let above = band_power(tail, at(9.0), at(12.0));
        // Dry is 0.65 of a 0.5-amplitude tone: power (0.325^2)/2 = 0.053.
        assert!((0.040..0.066).contains(&dry), "dry power {dry}");
        for (name, voice) in [("third", third), ("fifth", fifth)] {
            let ratio = voice / dry;
            assert!(
                (0.12..0.50).contains(&ratio),
                "{name} power {voice} ratio {ratio}"
            );
        }
        // Nothing sings an octave up: the band above the fifth is quiet.
        assert!(above < 0.25 * third, "above {above} third {third}");
        let ratio = rms(tail) / rms(&input[24_000..]);
        assert!((0.65..1.0).contains(&ratio), "rms ratio {ratio}");
        assert!(tail.iter().all(|y| y.is_finite() && y.abs() <= 1.0));
    }

    #[test]
    fn harmony_tracks_a_different_root_and_stays_silent_on_silence() {
        let input = tone(330.0, 0.5, 48_000);
        let output = run(
            VoiceEffects {
                style: STYLE_HARMONY,
                ..Default::default()
            },
            &input,
        );
        let tail = &output[24_000..];
        let at = |semitones: f32| 330.0 * 2.0f32.powf(semitones / 12.0);
        let dry = band_power(tail, at(-2.0), at(2.0));
        let third = band_power(tail, at(2.0), at(5.5));
        let fifth = band_power(tail, at(5.5), at(9.0));
        assert!(third > 0.12 * dry, "third {third} dry {dry}");
        assert!(fifth > 0.12 * dry, "fifth {fifth} dry {dry}");
        let silence = run(
            VoiceEffects {
                style: STYLE_HARMONY,
                ..Default::default()
            },
            &vec![0.0; 4800],
        );
        assert!(silence.iter().all(|&y| y == 0.0));
    }

    /// The harmonizer's cost per 20 ms frame:
    /// `cargo test -p voice --release --lib -- --ignored --nocapture harmony_cost`.
    #[test]
    #[ignore]
    fn harmony_cost() {
        let input = tone(220.0, 0.5, 960);
        let mut f = Filter::new(VoiceEffects {
            style: STYLE_HARMONY,
            ..Default::default()
        });
        let rounds = 20_000u32;
        let start = std::time::Instant::now();
        let mut acc = 0.0f32;
        for _ in 0..rounds {
            for &x in &input {
                acc += f.process(std::hint::black_box(x));
            }
        }
        std::hint::black_box(acc);
        println!("harmony per 20 ms frame: {:?}", start.elapsed() / rounds);
    }
}
