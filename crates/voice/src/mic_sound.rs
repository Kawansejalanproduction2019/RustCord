// RustCord addition (not from Serein); MIT OR Apache-2.0 like the rest of the crate.
//! Soundboard sounds and live application audio played into your own outgoing voice
//! (RustCord's MicSoundboard plugin), for calls where Discord's soundboard can't be used.
//!
//! The client decodes a sound before it plays (mono, 48 kHz, its volume applied) and
//! hands the finished buffer over through a preallocated ring; live application audio
//! arrives as a continuous stream of mono 48 kHz samples through a second ring. The audio
//! worker adds both to the processed microphone, after echo cancellation, noise
//! suppression and the microphone volume, so noise suppression can't take them out, and
//! after the send gate, so a closed gate (Push to Talk up, a quiet room) sends them alone
//! and never the microphone; then the Opus encoder. Nothing on the worker's side
//! allocates or frees: the client keeps a copy of every sound it handed over and lets go
//! of it itself once the worker is done. While nothing plays, the worker's whole cost is
//! three relaxed atomic loads and one branch per 20 ms frame.
//!
//! A scene ambience (rain, a cafe, lo-fi chords) is generated procedurally on
//! the worker itself, sample by sample over fixed state: no audio assets, no
//! allocation. It has its own volume, fades in and out (and through silence
//! when the scene changes), and ducks under your own voice. It mixes in at
//! exactly the same point as a sound, so it goes out as your voice whatever
//! the other side runs, and a closed send gate sends the scene alone while
//! a muted microphone sends nothing at all (the worker never sees a frame).
use crate::Frame;
use crate::activity::InputGate;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

/// A sound ready to mix: mono 48 kHz samples with its volume applied.
pub(crate) type MicSound = Arc<[f32]>;

/// Sounds that can wait for the worker at once (it takes them every 20 ms).
const WAITING: usize = 4;
/// Sounds that can play over each other; one more is skipped.
const VOICES: usize = 4;
/// Live application audio that can wait for the worker: 8192 samples, about 170 ms.
const LIVE: usize = 8192;
/// Scene changes that can wait for the worker (only the last one matters).
const SCENE_WAITING: usize = 8;

/// Scene ambience ids. The rencord MicSoundboard plugin mirrors these
/// numbers in its settings; the two must stay in step.
pub(crate) const SCENE_OFF: u8 = 0;
pub(crate) const SCENE_RAIN: u8 = 1;
pub(crate) const SCENE_CAFE: u8 = 2;
pub(crate) const SCENE_LOFI: u8 = 3;

/// A mic sound plays in the running call: its frames count as speech for your own
/// speaking indicator, whatever the input sensitivity or Push to Talk say.
static PLAYING: AtomicBool = AtomicBool::new(false);

/// Whether a mic sound plays in the running call.
pub(crate) fn playing() -> bool {
    PLAYING.load(Ordering::Relaxed)
}

/// The client's end: hands sounds to the worker.
pub(crate) struct Sender {
    ring: rtrb::Producer<MicSound>,
    /// Live application audio samples (mono 48 kHz, volume applied).
    live: rtrb::Producer<f32>,
    /// Sounds handed over so far, counted after each one is in the ring.
    queued: Arc<AtomicU64>,
    /// Live samples handed over so far, counted after they are in the ring.
    live_queued: Arc<AtomicU64>,
    /// Scene settings for the worker, packed (see [`pack_scene`]).
    scene: rtrb::Producer<u64>,
    /// Scene settings handed over so far, counted after each is in the ring.
    scene_queued: Arc<AtomicU64>,
    /// The last scene setting handed over, so repeats cost nothing.
    scene_sent: u64,
    /// A copy of each sound handed over, so the worker never drops the last one (which
    /// would free it on the worker). Those the worker is done with go on the next hand-over.
    kept: Vec<MicSound>,
}

/// The audio worker's end: mixes the sounds into the microphone.
pub(crate) struct Player {
    ring: rtrb::Consumer<MicSound>,
    /// Live application audio samples (mono 48 kHz, volume applied).
    live: rtrb::Consumer<f32>,
    queued: Arc<AtomicU64>,
    live_queued: Arc<AtomicU64>,
    /// Sounds taken from the ring so far.
    taken: u64,
    /// Live samples taken from the ring so far.
    live_taken: u64,
    /// Scene settings waiting for the worker.
    scene_ring: rtrb::Consumer<u64>,
    scene_queued: Arc<AtomicU64>,
    /// Scene settings taken from the ring so far.
    scene_taken: u64,
    /// The scene ambience generator and its fade/duck state.
    scene: ScenePlayer,
    /// `queued` reads this while nothing plays; `u64::MAX` while something does.
    idle_at: u64,
    /// The sounds playing and how far each has got.
    voices: [Option<(MicSound, usize)>; VOICES],
}

/// A connected pair for one call.
pub(crate) fn channel() -> (Sender, Player) {
    let (ring, incoming) = rtrb::RingBuffer::new(WAITING);
    let (live, live_incoming) = rtrb::RingBuffer::new(LIVE);
    let (scene, scene_incoming) = rtrb::RingBuffer::new(SCENE_WAITING);
    let queued = Arc::new(AtomicU64::new(0));
    let live_queued = Arc::new(AtomicU64::new(0));
    let scene_queued = Arc::new(AtomicU64::new(0));
    let sender = Sender {
        ring,
        live,
        queued: queued.clone(),
        live_queued: live_queued.clone(),
        scene,
        scene_queued: scene_queued.clone(),
        scene_sent: 0,
        kept: Vec::with_capacity(WAITING + VOICES),
    };
    let player = Player {
        ring: incoming,
        live: live_incoming,
        queued,
        live_queued,
        taken: 0,
        live_taken: 0,
        scene_ring: scene_incoming,
        scene_queued,
        scene_taken: 0,
        scene: ScenePlayer::default(),
        idle_at: 0,
        voices: Default::default(),
    };
    (sender, player)
}

impl Sender {
    /// Hand `sound` to the worker; false if it is empty or too many wait already.
    pub fn play(&mut self, sound: MicSound) -> bool {
        // Only this copy left: the worker has finished with it (or skipped it).
        self.kept.retain(|kept| Arc::strong_count(kept) > 1);
        if sound.is_empty() || self.ring.push(sound.clone()).is_err() {
            return false;
        }
        self.kept.push(sound);
        self.queued.fetch_add(1, Ordering::Release);
        true
    }

    /// Hand live application audio to the worker: mono 48 kHz samples with its volume
    /// applied. Samples the ring has no room for are dropped, bounding the delay; returns
    /// how many were queued.
    pub fn push_live(&mut self, samples: &[f32]) -> usize {
        let mut pushed = 0;
        for &sample in samples {
            if self.live.push(sample).is_err() {
                break;
            }
            pushed += 1;
        }
        if pushed != 0 {
            self.live_queued.fetch_add(pushed as u64, Ordering::Release);
        }
        pushed
    }

    /// Set the scene ambience mixed into the outgoing voice: which scene
    /// ([`SCENE_OFF`] for none), its own volume in percent (0 to 100), and
    /// whether it ducks under your voice. Fades are the worker's. Sending
    /// the setting already in force is free; false only if changes are
    /// already waiting faster than the worker takes them (every 20 ms).
    pub fn set_scene(&mut self, scene: u8, volume_percent: u8, duck: bool) -> bool {
        let packed = pack_scene(scene, volume_percent, duck);
        if packed == self.scene_sent {
            return true;
        }
        if self.scene.push(packed).is_err() {
            return false;
        }
        self.scene_sent = packed;
        self.scene_queued.fetch_add(1, Ordering::Release);
        true
    }
}

/// One scene setting in a word: scene id, volume percent, duck flag.
/// Off packs to 0 whatever the other fields say, so turning the scene off
/// and on again at the same volume still registers as a change.
fn pack_scene(scene: u8, volume_percent: u8, duck: bool) -> u64 {
    if scene == SCENE_OFF {
        return 0;
    }
    u64::from(scene) | u64::from(volume_percent.min(100)) << 8 | u64::from(duck) << 16
}

impl Player {
    /// Add the sounds playing to `frame` (the processed microphone, 20 ms); true if any
    /// did, so the frame goes out as speech. Nothing playing costs one load and one branch.
    #[inline]
    pub fn mix(&mut self, frame: &mut Frame) -> bool {
        if self.queued.load(Ordering::Relaxed) == self.idle_at
            && self.live_queued.load(Ordering::Relaxed) == self.live_taken
            && self.scene_queued.load(Ordering::Relaxed) == self.scene_taken
            && !self.scene.active()
        {
            return false;
        }
        self.mix_playing(frame)
    }

    /// Run the send gate over `frame` (the processed microphone) at `threshold`, then add
    /// the sounds playing; true if the frame goes out. A sound goes out whatever the gate
    /// says, but the microphone only where the gate lets it through: a closed gate left
    /// silence, so the sound plays alone.
    #[inline]
    pub fn mix_after_gate(
        &mut self,
        gate: &mut InputGate,
        frame: &mut Frame,
        threshold: i16,
        speech: Option<bool>,
    ) -> bool {
        let open = gate.apply(frame, Some(threshold), speech);
        if self.mix(frame) && !open {
            // (The frames the gate kept as a word's lead-in have had their turn, under the
            // sound: they aren't sent again when the gate opens.)
            gate.forget();
            return true;
        }
        open
    }

    #[inline(never)]
    fn mix_playing(&mut self, frame: &mut Frame) -> bool {
        while let Ok(packed) = self.scene_ring.pop() {
            self.scene_taken += 1;
            self.scene.configure(packed);
        }
        while let Ok(sound) = self.ring.pop() {
            self.taken += 1;
            // (With every voice busy the sound is skipped: dropping it only lets go of a
            // copy, the client keeps another.)
            if let Some(free) = self.voices.iter_mut().find(|voice| voice.is_none()) {
                *free = Some((sound, 0));
            }
        }
        let mut mixed = false;
        for voice in &mut self.voices {
            let Some((sound, at)) = voice else {
                continue;
            };
            *at = add(frame, sound, *at);
            mixed = true;
            if *at >= sound.len() {
                *voice = None;
            }
        }
        // Live application audio fills the frame from its start, as many samples as the
        // ring holds (the rest of the frame is the microphone alone).
        let mut live = false;
        for sample in frame.iter_mut() {
            let Ok(next) = self.live.pop() else {
                break;
            };
            *sample += next;
            self.live_taken += 1;
            live = true;
        }
        // The scene ducks under what is already in the frame (your voice,
        // sounds, application audio), so its level is judged before it adds
        // its own. A scene still fading counts as playing: its frames go
        // out even under a closed gate, like a sound's.
        let scene = self.scene.mix(frame);
        if mixed || live || scene {
            clamp(frame);
        }
        let more_voices = self.voices.iter().any(Option::is_some);
        let more_live = self.live_taken != self.live_queued.load(Ordering::Relaxed);
        self.idle_at = if more_voices { u64::MAX } else { self.taken };
        PLAYING.store(
            more_voices || more_live || self.scene.active(),
            Ordering::Relaxed,
        );
        mixed || live || scene
    }

    /// Stop every sound, and skip those waiting: the microphone was muted, reopened or
    /// flushed, so what is left would come out late. Never resumed.
    pub fn stop(&mut self) {
        while self.ring.pop().is_ok() {
            self.taken += 1;
        }
        while self.live.pop().is_ok() {
            self.live_taken += 1;
        }
        self.voices = Default::default();
        // The scene keeps its setting but not its level: on return it fades
        // back in instead of arriving at full volume mid-word.
        self.scene.silence();
        PLAYING.store(false, Ordering::Relaxed);
        self.idle_at = self.taken;
    }
}

/// Add `sound` from sample `at` onwards to `frame`; returns where it got to.
fn add(frame: &mut [f32], sound: &[f32], at: usize) -> usize {
    let rest = sound.get(at..).unwrap_or_default();
    let n = rest.len().min(frame.len());
    for (out, sample) in frame[..n].iter_mut().zip(rest) {
        *out += sample;
    }
    at + n
}

/// Keep a mixed frame within full scale.
fn clamp(frame: &mut [f32]) {
    for sample in frame {
        *sample = sample.clamp(-1.0, 1.0);
    }
}

/// The scene ambience on the worker: a procedural generator plus the fade
/// and duck gains. Everything is fixed state; `mix` never allocates.
#[derive(Default)]
struct ScenePlayer {
    /// The scene the user asked for, and its volume (0 to 1) and duck flag.
    wanted: u8,
    volume: f32,
    duck: bool,
    /// The scene the generator is actually playing. A change fades the old
    /// scene out first, then swaps the generator at silence and fades in,
    /// so switching scenes never clicks or jumps.
    playing: u8,
    generator: SceneGen,
    /// Fade gain, slewed toward the volume (or 0) at [`Self::FADE_RATE`].
    gain: f32,
    /// Duck gain (1, or [`Self::DUCK_LEVEL`] under your voice).
    duck_gain: f32,
    /// Envelope of what is already in the frame, for ducking.
    env: f32,
}

impl ScenePlayer {
    /// Full-scale fade in about 1.2 s, per sample.
    const FADE_RATE: f32 = 1.0 / (48_000.0 * 1.2);
    /// How far the scene drops under your voice.
    const DUCK_LEVEL: f32 = 0.25;
    /// Duck attack (down) in about 80 ms, release (up) in about 700 ms.
    const DUCK_DOWN: f32 = (1.0 - Self::DUCK_LEVEL) / (48_000.0 * 0.08);
    const DUCK_UP: f32 = (1.0 - Self::DUCK_LEVEL) / (48_000.0 * 0.7);

    fn configure(&mut self, packed: u64) {
        self.wanted = (packed & 0xff) as u8;
        self.volume = ((packed >> 8) & 0xff) as f32 / 100.0;
        self.duck = packed >> 16 & 1 != 0;
    }

    /// Audible, fading, or about to fade in: frames must keep going out.
    fn active(&self) -> bool {
        self.gain > 0.0 || (self.wanted != SCENE_OFF && self.volume > 0.0)
    }

    fn silence(&mut self) {
        self.gain = 0.0;
        self.duck_gain = 1.0;
        self.env = 0.0;
    }

    /// Add the scene to `frame`; true while it is audible or fading.
    fn mix(&mut self, frame: &mut Frame) -> bool {
        if !self.active() && self.playing == self.wanted {
            return false;
        }
        // Your voice as the frame already holds it, before the scene adds
        // its own level: peak with a fast attack and a slow release, so a
        // pause between words does not pump the ambience back up.
        let peak = frame.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        let coeff = if peak > self.env { 0.5 } else { 0.05 };
        self.env += coeff * (peak - self.env);
        let duck_target = if self.duck && self.env > 0.08 {
            Self::DUCK_LEVEL
        } else {
            1.0
        };
        let mut audible = false;
        for sample in frame.iter_mut() {
            if self.playing != self.wanted && self.gain <= 0.001 {
                self.playing = self.wanted;
                self.generator = SceneGen::new(self.playing);
                self.gain = 0.0;
            }
            let target = if self.playing == self.wanted {
                self.volume
            } else {
                0.0
            };
            self.gain = slew(self.gain, target, Self::FADE_RATE);
            let rate = if duck_target < self.duck_gain {
                Self::DUCK_DOWN
            } else {
                Self::DUCK_UP
            };
            self.duck_gain = slew(self.duck_gain, duck_target, rate);
            if self.gain > 0.0 && self.playing != SCENE_OFF {
                *sample += self.generator.next() * self.gain * self.duck_gain;
                audible = true;
            }
        }
        audible || self.active()
    }
}

/// Move `value` toward `target` by at most `rate`.
fn slew(value: f32, target: f32, rate: f32) -> f32 {
    if value < target {
        (value + rate).min(target)
    } else {
        (value - rate).max(target)
    }
}

/// One scene's procedural generator. Deterministic (a fixed-seed LCG), so a
/// scene sounds the same every time and tests can measure it exactly. Each
/// scene is trimmed to roughly the same loudness at volume 100 %.
struct SceneGen {
    kind: u8,
    noise: u32,
    /// One-pole lowpass states, reused differently per scene.
    lp: [f32; 4],
    /// Slow LFO phase in cycles.
    lfo: f32,
    /// Lo-fi chord voice phases, chord index and samples into the chord.
    phases: [f32; 4],
    chord: usize,
    chord_at: usize,
    /// Cafe cup-clink: decaying sine envelope, phase and frequency.
    clink_env: f32,
    clink_phase: f32,
    clink_freq: f32,
    /// Vinyl crackle decay (lo-fi).
    crackle: f32,
}

impl Default for SceneGen {
    fn default() -> Self {
        Self::new(SCENE_OFF)
    }
}

impl SceneGen {
    fn new(kind: u8) -> Self {
        Self {
            kind,
            noise: 0x2545_f491,
            lp: [0.0; 4],
            lfo: 0.0,
            phases: [0.0; 4],
            chord: 0,
            chord_at: 0,
            clink_env: 0.0,
            clink_phase: 0.0,
            clink_freq: 0.0,
            crackle: 0.0,
        }
    }

    /// White noise in -1..1 from the LCG (the whisper's generator, scaled
    /// to be centred on zero: a DC offset would saturate the cafe rumble).
    fn white(&mut self) -> f32 {
        self.noise = self
            .noise
            .wrapping_mul(1_664_525)
            .wrapping_add(1_013_904_223);
        ((self.noise >> 8) as f32 / 8_388_608.0) - 1.0
    }

    fn next(&mut self) -> f32 {
        match self.kind {
            SCENE_RAIN => self.rain(),
            SCENE_CAFE => self.cafe(),
            SCENE_LOFI => self.lofi(),
            _ => 0.0,
        }
    }

    /// Rain: filtered noise, a hiss body over a low patter rumble, swelling
    /// slowly as if gusts pass.
    fn rain(&mut self) -> f32 {
        let white = self.white();
        self.lp[0] += 0.10 * (white - self.lp[0]);
        self.lp[1] += 0.10 * (self.lp[0] - self.lp[1]);
        self.lp[2] += 0.015 * (white - self.lp[2]);
        self.lfo = (self.lfo + 0.09 / 48_000.0).fract();
        let swell = 0.85 + 0.15 * (self.lfo * std::f32::consts::TAU).sin();
        (self.lp[1] * 2.45 + (white - self.lp[2]) * 0.07) * swell
    }

    /// Cafe: a low room rumble, unintelligible murmur (band-passed noise
    /// breathing at speech-ish rates, no words in it), and a cup clink now
    /// and then.
    fn cafe(&mut self) -> f32 {
        let white = self.white();
        // Rumble: a leaky integrator, brown-ish.
        self.lp[0] = self.lp[0] * 0.998 + white * 0.02;
        // Murmur band: between two lowpasses.
        self.lp[1] += 0.22 * (white - self.lp[1]);
        self.lp[2] += 0.035 * (white - self.lp[2]);
        self.lfo = (self.lfo + 1.0 / 48_000.0).fract();
        let t = self.lfo * std::f32::consts::TAU;
        let murmur_env = 0.45 + 0.30 * (t * 0.37).sin() + 0.25 * (t * 0.83 + 1.7).sin();
        // A clink about every two seconds on average.
        if self.noise % 96_000 == 0 {
            self.clink_env = 0.16;
            self.clink_freq = 1_900.0 + (self.noise % 1_600) as f32;
            self.clink_phase = 0.0;
        }
        let clink = self.clink_env * (self.clink_phase * std::f32::consts::TAU).sin();
        self.clink_phase = (self.clink_phase + self.clink_freq / 48_000.0).fract();
        self.clink_env *= 0.999_55;
        (self.lp[0] * 2.6 + (self.lp[1] - self.lp[2]) * 0.55 * murmur_env.max(0.0) + clink) * 0.52
    }

    /// Lo-fi: a warm four-chord pad loop (Am7, Fmaj7, Cmaj7, G6; four
    /// seconds a chord, breathing in and out so changes never click) over
    /// vinyl hiss and crackle. The chords are plain frequencies, written
    /// here: no sample, no recording.
    fn lofi(&mut self) -> f32 {
        const CHORDS: [[f32; 4]; 4] = [
            [110.00, 164.81, 196.00, 261.63], // Am7
            [87.31, 174.61, 220.00, 261.63],  // Fmaj7
            [130.81, 196.00, 246.94, 329.63], // Cmaj7
            [98.00, 196.00, 246.94, 329.63],  // G6
        ];
        const CHORD_LEN: usize = 48_000 * 4;
        let white = self.white();
        // Wow: the whole pad drifts a few cents, slowly.
        self.lfo = (self.lfo + 0.11 / 48_000.0).fract();
        let wow = 1.0 + 0.0015 * (self.lfo * std::f32::consts::TAU).sin();
        let mut pad = 0.0;
        for (voice, phase) in self.phases.iter_mut().enumerate() {
            let freq = CHORDS[self.chord][voice] * wow;
            *phase = (*phase + freq / 48_000.0).fract();
            let angle = *phase * std::f32::consts::TAU;
            pad += angle.sin() + 0.25 * (2.0 * angle).sin();
        }
        // Breathe: 0.8 s in, 0.8 s out, per chord.
        let at = self.chord_at as f32;
        let edge = 48_000.0 * 0.8;
        let env = (at / edge)
            .min((CHORD_LEN as f32 - at) / edge)
            .clamp(0.0, 1.0);
        let env = env * env * (3.0 - 2.0 * env);
        self.chord_at += 1;
        if self.chord_at >= CHORD_LEN {
            self.chord_at = 0;
            self.chord = (self.chord + 1) % CHORDS.len();
        }
        // Warmth: one lowpass over the pad. Hiss and crackle on top.
        self.lp[0] += 0.08 * (pad * 0.16 * env - self.lp[0]);
        if self.noise % 2_400 == 0 {
            self.crackle = ((self.noise >> 16) as f32 / 65_536.0 - 0.5) * 0.10;
        }
        self.crackle *= 0.92;
        self.lp[0] * 1.25 + white * 0.006 + self.crackle
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sound(samples: &[f32]) -> MicSound {
        Arc::from(samples)
    }

    impl Player {
        /// Something plays (the shared [`PLAYING`] flag is the running call's, which
        /// tests running at the same time would share).
        fn busy(&self) -> bool {
            self.voices.iter().any(Option::is_some)
        }
    }

    #[test]
    fn a_sound_is_added_to_the_microphone_and_clamped() {
        let (mut send, mut play) = channel();
        let mut frame = [0.25; 960];
        assert!(!play.mix(&mut frame), "nothing plays");
        assert_eq!(frame, [0.25; 960]);
        assert!(send.play(sound(&[0.5; 960])));
        assert!(play.mix(&mut frame));
        assert!(frame.iter().all(|s| (*s - 0.75).abs() < 1e-6), "sums");
        // Loud sound over a loud microphone: kept within full scale.
        assert!(send.play(sound(&[0.9, -0.9, 0.3])));
        let mut loud = [0.5; 960];
        loud[1] = -0.5;
        assert!(play.mix(&mut loud));
        assert_eq!(&loud[..4], &[1.0, -1.0, 0.8, 0.5]);
    }

    #[test]
    fn a_sound_ends_part_way_through_a_frame_and_then_nothing_plays() {
        let (mut send, mut play) = channel();
        // 960 + 100 samples: one whole frame, then 100 samples of the next.
        let samples: Vec<f32> = (0..1060).map(|i| if i < 960 { 0.1 } else { 0.2 }).collect();
        assert!(send.play(Arc::from(samples)));
        let mut first = [0.0; 960];
        assert!(play.mix(&mut first));
        assert!(play.busy(), "still playing after the first frame");
        let mut second = [0.0; 960];
        assert!(play.mix(&mut second));
        assert!(second[..100].iter().all(|s| (*s - 0.2).abs() < 1e-6));
        assert!(second[100..].iter().all(|s| *s == 0.0), "stops at its end");
        assert!(!play.busy());
        let mut third = [0.0; 960];
        assert!(!play.mix(&mut third), "idle again");
        assert_eq!(play.idle_at, play.taken);
    }

    #[test]
    fn sounds_play_over_each_other() {
        let (mut send, mut play) = channel();
        assert!(send.play(sound(&[0.1; 2000])));
        let mut frame = [0.0; 960];
        play.mix(&mut frame);
        assert!(send.play(sound(&[0.2; 500])));
        let mut frame = [0.0; 960];
        assert!(play.mix(&mut frame));
        assert!((frame[0] - 0.3).abs() < 1e-6 && (frame[499] - 0.3).abs() < 1e-6);
        assert!((frame[500] - 0.1).abs() < 1e-6, "the short one ended");
    }

    #[test]
    fn stopping_drops_what_plays_and_what_waits() {
        let (mut send, mut play) = channel();
        assert!(send.play(sound(&[0.5; 5000])));
        play.mix(&mut [0.0; 960]);
        assert!(send.play(sound(&[0.5; 5000])));
        play.stop();
        assert!(!play.busy());
        let mut frame = [0.0; 960];
        assert!(!play.mix(&mut frame), "nothing resumes");
        assert_eq!(frame, [0.0; 960]);
        // The next sound plays from its start.
        assert!(send.play(sound(&[0.25; 960])));
        assert!(play.mix(&mut frame) && frame[0] == 0.25);
    }

    #[test]
    fn the_worker_never_holds_the_last_copy() {
        let (mut send, mut play) = channel();
        let first = sound(&[0.1; 100]);
        let watch = Arc::downgrade(&first);
        assert!(send.play(first));
        play.mix(&mut [0.0; 960]);
        // Only the sender's copy is left: the worker let go of its own without freeing.
        assert_eq!(watch.strong_count(), 1);
        assert!(send.play(sound(&[0.1; 100])));
        assert_eq!(
            watch.strong_count(),
            0,
            "freed by the sender on the next hand-over"
        );
        assert!(!send.play(sound(&[])), "an empty sound is refused");
    }

    #[test]
    fn a_full_ring_refuses_more() {
        let (mut send, _play) = channel();
        for _ in 0..WAITING {
            assert!(send.play(sound(&[0.1; 10])));
        }
        assert!(!send.play(sound(&[0.1; 10])));
    }

    #[test]
    fn a_closed_gate_sends_the_sound_alone() {
        let _effects_serial = crate::effects::TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (mut send, mut play) = channel();
        let mut gate = InputGate::default();
        // Push to Talk up (the gate's i16::MAX): the microphone stays home, the sound goes.
        let mut frame = [0.5; 960];
        assert!(send.play(sound(&[0.1; 1920])));
        assert!(play.mix_after_gate(&mut gate, &mut frame, i16::MAX, None));
        assert!(
            frame.iter().all(|s| (*s - 0.1).abs() < 1e-6),
            "the sound, not the mic"
        );
        // Speech opens the gate mid-sound: both, and the frame the gate kept from before
        // isn't sent again as a lead-in (it went out under the sound).
        let mut frame = [0.5; 960];
        assert!(play.mix_after_gate(&mut gate, &mut frame, -55, None));
        assert!(gate.take_lead().is_empty());
        assert!(frame[959] > 0.55, "the microphone ramps in under the sound");
        // Without a sound a closed gate sends nothing, as before.
        let mut frame = [0.5; 960];
        assert!(!play.mix_after_gate(&mut InputGate::default(), &mut frame, i16::MAX, None));
        assert_eq!(frame, [0.0; 960]);
    }

    #[test]
    fn live_audio_streams_continuously_and_goes_idle() {
        let (mut send, mut play) = channel();
        // 2000 samples: two whole frames and 80 samples.
        let samples: Vec<f32> = (0..2000)
            .map(|i| {
                if i < 960 {
                    0.1
                } else if i < 1920 {
                    0.2
                } else {
                    0.3
                }
            })
            .collect();
        assert_eq!(send.push_live(&samples), 2000);
        let mut first = [0.25; 960];
        assert!(play.mix(&mut first));
        assert!(
            first.iter().all(|s| (*s - 0.35).abs() < 1e-6),
            "first frame adds the mic and the stream"
        );
        let mut second = [0.0; 960];
        assert!(play.mix(&mut second));
        assert!(
            second.iter().all(|s| (*s - 0.2).abs() < 1e-6),
            "next frame plays the rest of the stream"
        );
        assert_eq!(play.live_taken, 1920, "still 80 samples to play");
        let mut third = [0.0; 960];
        assert!(play.mix(&mut third));
        assert!(third[..80].iter().all(|s| (*s - 0.3).abs() < 1e-6));
        assert!(third[80..].iter().all(|s| *s == 0.0));
        assert_eq!(play.live_taken, 2000);
        let mut fourth = [0.0; 960];
        assert!(!play.mix(&mut fourth), "idle again");
        assert_eq!(fourth, [0.0; 960]);
    }

    #[test]
    fn live_audio_mixes_with_sounds_and_clamps() {
        let (mut send, mut play) = channel();
        assert_eq!(send.push_live(&[0.7; 960]), 960);
        assert!(send.play(sound(&[0.6; 960])));
        let mut frame = [0.1; 960];
        assert!(play.mix(&mut frame));
        assert!(
            frame.iter().all(|s| (*s - 1.0).abs() < 1e-6),
            "clamped at full scale"
        );
        assert_eq!(send.push_live(&[]), 0);
    }

    #[test]
    fn a_full_live_ring_bounds_the_delay() {
        let (mut send, _play) = channel();
        assert_eq!(send.push_live(&vec![0.1; LIVE + 10]), LIVE);
        assert_eq!(send.push_live(&[0.1; 10]), 0, "nothing more fits");
    }

    #[test]
    fn stopping_drops_live_audio() {
        let (mut send, mut play) = channel();
        assert_eq!(send.push_live(&[0.5; 2000]), 2000);
        play.mix(&mut [0.0; 960]);
        play.stop();
        let mut frame = [0.0; 960];
        assert!(!play.mix(&mut frame), "nothing resumes");
        assert_eq!(frame, [0.0; 960]);
        assert_eq!(send.push_live(&[0.25; 960]), 960);
        assert!(play.mix(&mut frame) && frame[0] == 0.25);
    }

    /// The worker's cost per 20 ms frame, idle and with a sound playing:
    /// `cargo test -p voice --release --lib -- --ignored --nocapture mic_sound_cost`.
    #[test]
    #[ignore]
    fn mic_sound_cost() {
        let (mut send, mut play) = channel();
        let mut frame = [0.01; 960];
        let rounds = 200_000u32;
        let start = std::time::Instant::now();
        for _ in 0..rounds {
            std::hint::black_box(play.mix(std::hint::black_box(&mut frame)));
        }
        let idle = start.elapsed() / rounds;
        // A 5 s sound, restarted whenever it ends.
        let long = sound(&vec![0.001; 240_000]);
        let start = std::time::Instant::now();
        for _ in 0..rounds {
            if !play.busy() {
                send.play(long.clone());
            }
            std::hint::black_box(play.mix(std::hint::black_box(&mut frame)));
        }
        let busy = start.elapsed() / rounds;
        println!("mic sound per 20 ms frame: idle {idle:?}, playing {busy:?}");
    }
    fn frame_rms(frame: &Frame) -> f32 {
        (frame.iter().map(|x| x * x).sum::<f32>() / frame.len() as f32).sqrt()
    }

    fn mean(levels: &[f32]) -> f32 {
        levels.iter().sum::<f32>() / levels.len() as f32
    }

    /// Mix `frames` silent frames; returns each frame's RMS.
    fn scene_frames(play: &mut Player, frames: usize) -> Vec<f32> {
        (0..frames)
            .map(|_| {
                let mut frame = [0.0; 960];
                play.mix(&mut frame);
                frame_rms(&frame)
            })
            .collect()
    }

    #[test]
    fn every_scene_is_bounded_and_about_as_loud_as_the_others() {
        for scene in [SCENE_RAIN, SCENE_CAFE, SCENE_LOFI] {
            let mut g = SceneGen::new(scene);
            let out: Vec<f32> = (0..48_000 * 8).map(|_| g.next()).collect();
            assert!(out.iter().all(|x| x.is_finite()), "scene {scene}");
            let tail = &out[48_000 * 2..];
            let rms = (tail.iter().map(|x| x * x).sum::<f32>() / tail.len() as f32).sqrt();
            assert!((0.15..0.35).contains(&rms), "scene {scene} rms {rms}");
            let peak = tail.iter().fold(0.0f32, |m, x| m.max(x.abs()));
            assert!(peak < 1.25, "scene {scene} peak {peak}");
        }
        // Rain is hiss (many zero crossings), lo-fi is a pad (few).
        let crossings = |scene| {
            let mut g = SceneGen::new(scene);
            let out: Vec<f32> = (0..48_000 * 4).map(|_| g.next()).collect();
            out.windows(2)
                .filter(|w| (w[0] < 0.0) != (w[1] < 0.0))
                .count()
        };
        assert!(crossings(SCENE_RAIN) > 2 * crossings(SCENE_LOFI));
        assert_eq!(SceneGen::new(SCENE_OFF).next(), 0.0);
        assert_eq!(SceneGen::new(200).next(), 0.0, "unknown scene stays silent");
    }

    #[test]
    fn a_scene_fades_in_and_out_and_then_nothing_plays() {
        let (mut send, mut play) = channel();
        let mut frame = [0.0; 960];
        assert!(!play.mix(&mut frame), "off by default");
        assert!(send.set_scene(SCENE_RAIN, 100, true));
        assert!(send.set_scene(SCENE_RAIN, 100, true), "repeats are free");
        let levels = scene_frames(&mut play, 150); // 3 s
        let steady = mean(&levels[125..]);
        assert!(levels[0] < 0.25 * steady, "fades in: {}", levels[0]);
        assert!(
            mean(&levels[60..85]) > 0.7 * steady,
            "mostly there by 1.5 s"
        );
        assert!((0.12..0.35).contains(&steady), "steady {steady}");
        assert!(send.set_scene(SCENE_OFF, 100, true));
        let levels = scene_frames(&mut play, 150);
        assert!(
            levels[0] > 0.5 * levels[0].max(0.1),
            "still audible at first"
        );
        assert!(levels[100] < 0.05, "faded out by 2 s: {}", levels[100]);
        let mut frame = [0.0; 960];
        assert!(!play.mix(&mut frame), "idle again");
        assert_eq!(frame, [0.0; 960]);
    }

    #[test]
    fn scene_volume_scales_the_ambience() {
        let steady = |volume| {
            let (mut send, mut play) = channel();
            assert!(send.set_scene(SCENE_CAFE, volume, false));
            mean(&scene_frames(&mut play, 150)[125..])
        };
        let (full, quarter) = (steady(100), steady(25));
        let ratio = quarter / full;
        assert!((0.15..0.40).contains(&ratio), "25% of {full} is {quarter}");
        assert_eq!(steady(0), 0.0, "volume 0 is silence");
    }

    #[test]
    fn a_scene_ducks_under_your_voice_and_recovers() {
        let (mut send, mut play) = channel();
        assert!(send.set_scene(SCENE_RAIN, 100, true));
        let steady = mean(&scene_frames(&mut play, 150)[125..]);
        // Speak over it: a loud steady frame; the scene's share is what is
        // left after the voice itself is taken back out.
        let mut ducked = 0.0;
        for _ in 0..50 {
            let mut frame = [0.4; 960];
            assert!(play.mix(&mut frame));
            ducked = frame_rms(&frame.map(|x| x - 0.4));
        }
        assert!(ducked < 0.5 * steady, "ducked {ducked} steady {steady}");
        // Stop speaking: the ambience comes back up.
        let recovered = mean(&scene_frames(&mut play, 100)[75..]);
        assert!(
            recovered > 0.7 * steady,
            "recovered {recovered} steady {steady}"
        );
        // With ducking off, the same voice leaves the scene alone.
        let (mut send, mut play) = channel();
        assert!(send.set_scene(SCENE_RAIN, 100, false));
        let steady = mean(&scene_frames(&mut play, 150)[125..]);
        let mut unducked = 0.0;
        for _ in 0..50 {
            let mut frame = [0.4; 960];
            play.mix(&mut frame);
            unducked = frame_rms(&frame.map(|x| x - 0.4));
        }
        assert!(
            unducked > 0.7 * steady,
            "unducked {unducked} steady {steady}"
        );
    }

    #[test]
    fn switching_scenes_fades_through_silence() {
        let (mut send, mut play) = channel();
        assert!(send.set_scene(SCENE_RAIN, 100, false));
        let steady = mean(&scene_frames(&mut play, 150)[125..]);
        assert!(send.set_scene(SCENE_LOFI, 100, false));
        let levels = scene_frames(&mut play, 250);
        let quietest = levels.iter().fold(f32::MAX, |m, l| m.min(*l));
        assert!(quietest < 0.3 * steady, "dips to {quietest} from {steady}");
        let arrived = mean(&levels[200..]);
        assert!(arrived > 0.6 * steady, "lo-fi arrives: {arrived}");
    }

    #[test]
    fn a_scene_sends_alone_under_a_closed_gate_and_stops_on_flush() {
        let (mut send, mut play) = channel();
        assert!(send.set_scene(SCENE_CAFE, 100, true));
        scene_frames(&mut play, 150);
        // Push to Talk up: the microphone stays home, the scene goes.
        let mut frame = [0.5; 960];
        assert!(play.mix_after_gate(&mut InputGate::default(), &mut frame, i16::MAX, None));
        assert!(
            frame_rms(&frame) > 0.05,
            "the scene, not the mic: {}",
            frame_rms(&frame)
        );
        assert!(frame.iter().all(|x| x.abs() < 0.9), "no microphone in it");
        // A flush (mute/unmute, reopen) silences it; it fades back in.
        play.stop();
        let levels = scene_frames(&mut play, 150);
        assert!(
            levels[0] < 0.25 * levels[149],
            "fades back: {} -> {}",
            levels[0],
            levels[149]
        );
    }

    /// The scene's cost per 20 ms frame, per scene:
    /// `cargo test -p voice --release --lib -- --ignored --nocapture scene_cost`.
    #[test]
    #[ignore]
    fn scene_cost() {
        for (name, scene) in [
            ("rain", SCENE_RAIN),
            ("cafe", SCENE_CAFE),
            ("lofi", SCENE_LOFI),
        ] {
            let (mut send, mut play) = channel();
            send.set_scene(scene, 100, true);
            let mut frame = [0.01; 960];
            scene_frames(&mut play, 100);
            let rounds = 100_000u32;
            let start = std::time::Instant::now();
            for _ in 0..rounds {
                std::hint::black_box(play.mix(std::hint::black_box(&mut frame)));
            }
            println!(
                "scene {name} per 20 ms frame: {:?}",
                start.elapsed() / rounds
            );
        }
    }
}
