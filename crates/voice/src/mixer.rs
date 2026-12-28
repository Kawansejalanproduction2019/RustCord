// Adapted from Serein (https://github.com/ViceVerse-cz/Serein) at commit a0e72cc,
// file `crates/discord-voice/src/mixer.rs`.
// Copyright (c) 2026 Serein contributors. Licensed under MIT OR Apache-2.0; RustCord's
// modifications are under the same terms. See crates/voice/NOTICE.md.
//! One bounded decoder and reorder window per authenticated remote speaker.
//!
//! RustCord: a lost packet is rebuilt from the next one's in-band FEC when it is here.
use crate::{
    Frame, Stereo,
    crypto::MAX_PARTICIPANTS,
    jitter::Jitter,
    receive_mix::{Chain, DUCK_GAIN, ReceiveMix},
};
use opus2::{Channels, Decoder};

struct Speaker {
    user: u64,
    ssrc: u32,
    decoder: Decoder,
    jitter: Jitter,
    pcm: Box<[f32; 5760]>,
    offset: usize,
    length: usize,
    activity: u8,
    /// Receive-side shaping for this voice (loudness, EQ, pan, denoise,
    /// Smart Mix duck); idle and free while nothing is chosen for them.
    chain: Chain,
    /// This tick's assembled 20 ms frame, before shaping.
    scratch: Box<Frame>,
    filled: usize,
    rms_db: f32,
    /// This tick's base gain (their User Volume / the default, 0 = muted
    /// for you), resolved in the first pass so Smart Mix never focuses on
    /// someone you cannot hear.
    gain: f32,
}
#[derive(Default)]
pub(crate) struct Mixer {
    speakers: Vec<Speaker>,
    /// Smart Mix's automatic focus: held while they keep talking, so two
    /// voices trading syllables do not duck each other in turns.
    auto_focus: Option<u64>,
    /// The focus the room is ducked for, and how many more ticks that
    /// lasts after they stop: a sentence pause must not let the room
    /// swell back up and duck again on the next word.
    last_focus: Option<u64>,
    focus_hold: u8,
}
impl Mixer {
    pub fn announce(&mut self, user: u64, ssrc: u32) -> Result<(), &'static str> {
        if self
            .speakers
            .iter()
            .any(|s| s.ssrc == ssrc && s.user != user)
        {
            return Err("Voice SSRC belongs to another participant");
        }
        if self
            .speakers
            .iter()
            .any(|s| s.user == user && s.ssrc == ssrc)
        {
            return Ok(());
        }
        self.remove(user);
        if self.speakers.len() >= MAX_PARTICIPANTS - 1 {
            return Err("Voice decoder budget exceeded");
        }
        self.speakers.push(Speaker {
            user,
            ssrc,
            decoder: Decoder::new(48_000, Channels::Mono)
                .map_err(|_| "Opus decoder initialization failed")?,
            jitter: Jitter::default(),
            pcm: Box::new([0.0; 5760]),
            offset: 0,
            length: 0,
            activity: 0,
            chain: Chain::new(),
            scratch: Box::new([0.0; 960]),
            filled: 0,
            rms_db: -100.0,
            gain: 1.0,
        });
        Ok(())
    }
    /// Free a decoder for `user` when all are taken: first one that never played anything,
    /// else one that is quiet now.
    pub fn make_room(&mut self, user: u64) {
        if self.speakers.len() < MAX_PARTICIPANTS - 1
            || self.speakers.iter().any(|s| s.user == user)
        {
            return;
        }
        let spare = self
            .speakers
            .iter()
            .position(|s| s.length == 0 && s.activity == 0)
            .or_else(|| self.speakers.iter().position(|s| s.activity == 0))
            .unwrap_or(0);
        self.speakers.remove(spare);
    }
    pub fn remove(&mut self, user: u64) {
        self.speakers.retain(|s| s.user != user);
    }
    pub fn user(&self, ssrc: u32) -> Option<u64> {
        self.speakers
            .iter()
            .find(|s| s.ssrc == ssrc)
            .map(|s| s.user)
    }
    pub fn push(&mut self, ssrc: u32, sequence: u16, opus: Vec<u8>) {
        if let Some(speaker) = self.speakers.iter_mut().find(|s| s.ssrc == ssrc) {
            speaker.jitter.push(sequence, opus);
        }
    }
    pub fn clear(&mut self) {
        for speaker in &mut self.speakers {
            speaker.jitter.clear();
            speaker.pcm.fill(0.0);
            speaker.offset = 0;
            speaker.length = 0;
            speaker.activity = 0;
            speaker.filled = 0;
            speaker.chain.clear();
        }
        self.auto_focus = None;
        self.last_focus = None;
        self.focus_hold = 0;
    }
    pub fn speaking(&self) -> impl Iterator<Item = u64> + '_ {
        self.speakers
            .iter()
            .filter(|s| s.activity > 0)
            .map(|s| s.user)
    }
    /// Someone is talking and heard: not turned all the way down (a local mute is volume 0).
    pub fn heard_speaking(&self, volumes: &[(u64, u16)]) -> bool {
        self.speakers.iter().any(|s| {
            s.activity > 0
                && volumes
                    .iter()
                    .take(64)
                    .find(|(user, _)| *user == s.user)
                    .is_none_or(|(_, percent)| *percent > 0)
        })
    }
    /// Mix one 20ms frame, preserving up to 120ms packets without bursting playback queues.
    #[cfg(test)]
    pub fn pop(&mut self) -> (Option<Frame>, bool) {
        self.pop_with_volumes(&[])
    }
    #[cfg(test)]
    pub fn pop_with_volumes(&mut self, volumes: &[(u64, u16)]) -> (Option<Frame>, bool) {
        // The mono mix, as before: the stereo mix averaged. With nothing
        // chosen in the receive mixer the two sides are identical, so this
        // is the old output sample for sample.
        let (stereo, heard) = self.pop_stereo(volumes, &ReceiveMix::default());
        (
            stereo.map(|frame| frame.map(|pair| (pair[0] + pair[1]) / 2.0)),
            heard,
        )
    }

    /// Mix one 20 ms stereo frame: each voice decoded, shaped by the
    /// receive mixer (`receive_mix.rs`) and panned, then summed. The
    /// person's User Volume percentage stays the base gain, applied last;
    /// loudness, EQ, pan, denoise and the Smart Mix duck multiply on top.
    pub fn pop_stereo(
        &mut self,
        volumes: &[(u64, u16)],
        receive: &ReceiveMix,
    ) -> (Option<Stereo>, bool) {
        self.pop_stereo_tap(volumes, receive, None)
    }

    /// [`Self::pop_stereo`], plus a recording tap: each participant's
    /// decoded frame (zero-padded to 20 ms) is handed to `tap` after
    /// decoding and before any shaping, gain or mixing, so a
    /// per-participant recording holds their voice as sent, not as heard.
    /// Only participants who produced audio this tick are tapped.
    pub fn pop_stereo_tap(
        &mut self,
        volumes: &[(u64, u16)],
        receive: &ReceiveMix,
        mut tap: Option<&mut dyn FnMut(u64, &Frame)>,
    ) -> (Option<Stereo>, bool) {
        let mut active = false;
        let mut heard = false;
        let limit = crate::volume_limit();
        // Nothing chosen: every voice is flat, so skip the per-person
        // lookups and keep the old mix exactly.
        let plain = receive.is_default();
        // First pass: assemble every voice's frame and level, so Smart Mix
        // knows who is speaking before anyone is ducked.
        for speaker in &mut self.speakers {
            speaker.gain = f32::from(
                volumes
                    .iter()
                    .take(64)
                    .find(|(user, _)| *user == speaker.user)
                    .map_or(100, |(_, percent)| (*percent).min(limit)),
            ) / 100.0;
            speaker.scratch.fill(0.0);
            let mut energy = 0.0;
            let mut filled = 0;
            let mut decoded = 0;
            while filled < 960 {
                if speaker.offset == speaker.length {
                    // The shortest supported packet is 2.5ms: at most eight decodes per tick.
                    if decoded == 8 {
                        break;
                    }
                    let Some(opus) = speaker.jitter.pop() else {
                        break;
                    };
                    decoded += 1;
                    let limit = if opus.is_empty() {
                        // Preserve the lost packet duration; long concealment drains over 20ms ticks.
                        speaker
                            .decoder
                            .get_last_packet_duration()
                            .unwrap_or(960)
                            .clamp(120, 5760) as usize
                    } else {
                        speaker.pcm.len()
                    };
                    // A lost packet whose successor is already here: Opus rebuilds it from
                    // the redundant copy senders put in the next packet (in-band FEC, as
                    // Discord's clients send it), better than guessing it from the past.
                    // A successor it can't decode falls back to plain concealment.
                    let rebuilt = if opus.is_empty() {
                        speaker.jitter.fec_source().and_then(|next| {
                            speaker
                                .decoder
                                .decode_float(next, &mut speaker.pcm[..limit], true)
                                .ok()
                        })
                    } else {
                        None
                    };
                    if rebuilt.is_some() {
                        crate::health::count(&crate::health::FEC_REBUILT);
                    }
                    let Some(length) = rebuilt.or_else(|| {
                        speaker
                            .decoder
                            .decode_float(&opus, &mut speaker.pcm[..limit], false)
                            .ok()
                    }) else {
                        continue;
                    };
                    speaker.offset = 0;
                    speaker.length = length;
                    heard |= !opus.is_empty() && opus != davey::OPUS_SILENCE_PACKET;
                }
                let count = (960 - filled).min(speaker.length - speaker.offset);
                for (assembled, sample) in speaker.scratch[filled..filled + count]
                    .iter_mut()
                    .zip(&speaker.pcm[speaker.offset..speaker.offset + count])
                {
                    if sample.is_finite() {
                        *assembled = *sample;
                        energy += sample * sample;
                    }
                }
                speaker.offset += count;
                filled += count;
                active |= count != 0;
            }
            speaker.filled = filled;
            if filled > 0
                && let Some(tap) = tap.as_deref_mut()
            {
                tap(speaker.user, &speaker.scratch);
            }
            speaker.rms_db = if filled > 0 {
                (10.0 * (energy / filled as f32).max(1e-12).log10()).clamp(-100.0, 0.0)
            } else {
                -100.0
            };
            speaker.activity = crate::activity::hold(energy, speaker.activity);
            // A denoised voice that you can hear is observed after RNNoise
            // in `mix_into`, from the voice as heard; everyone else (and a
            // denoised voice muted for you, whose chain never runs) learns
            // from the raw level here, so unmuting is already level.
            if plain || !(speaker.gain > 0.0 && receive.user(speaker.user).denoise) {
                speaker.chain.observe(speaker.rms_db, receive.loudness);
            }
        }
        // Smart Mix: the focus is who was chosen, or (automatic) the
        // loudest voice talking now, held while they keep talking. Only a
        // voice you can actually hear can be the focus: someone muted for
        // you must not duck the room, and a denoised voice is ranked by
        // its level after RNNoise, so their fan cannot take the focus.
        // A chosen focus who is not in this room at all (a room snapshot
        // from when they were) falls back to following the speaker,
        // instead of Smart Mix silently doing nothing.
        let level = |speaker: &Speaker| {
            if !plain && receive.user(speaker.user).denoise {
                speaker.chain.heard_db().unwrap_or(speaker.rms_db)
            } else {
                speaker.rms_db
            }
        };
        let speaking = |speaker: &Speaker| {
            speaker.gain > 0.0 && speaker.activity > 0 && level(speaker) > -45.0
        };
        let chosen = receive
            .focus
            .filter(|focus| self.speakers.iter().any(|s| s.user == *focus));
        let speaking_focus = if !receive.smart {
            self.auto_focus = None;
            None
        } else if let Some(focus) = chosen {
            self.auto_focus = None;
            self.speakers
                .iter()
                .any(|s| s.user == focus && speaking(s))
                .then_some(focus)
        } else {
            let held = self.auto_focus.filter(|focus| {
                self.speakers
                    .iter()
                    .any(|s| s.user == *focus && speaking(s))
            });
            let loudest = self
                .speakers
                .iter()
                .filter(|s| speaking(s))
                .max_by(|a, b| level(a).total_cmp(&level(b)));
            // The held focus keeps the room through syllable trading, but
            // not against a voice clearly louder as heard (6 dB): that is
            // someone else taking the floor, or a fan whose denoised level
            // only became known a frame after it grabbed the focus.
            self.auto_focus = match (held, loudest) {
                (Some(held), Some(loudest)) if loudest.user != held => {
                    let held_level = self
                        .speakers
                        .iter()
                        .find(|s| s.user == held)
                        .map_or(-100.0, &level);
                    if level(loudest) > held_level + 6.0 {
                        Some(loudest.user)
                    } else {
                        Some(held)
                    }
                }
                (held, loudest) => held.or_else(|| loudest.map(|s| s.user)),
            };
            self.auto_focus
        };
        // Ducking outlives the focus's last syllable by half a second, so
        // pauses inside a sentence do not pump the room; it still ends
        // soon after they are really done. A different chosen focus ends
        // the old one's hold at once.
        let focus = if let Some(focus) = speaking_focus {
            self.last_focus = Some(focus);
            self.focus_hold = 25;
            Some(focus)
        } else if receive.smart
            && self.focus_hold > 0
            && chosen.is_none_or(|focus| Some(focus) == self.last_focus)
            && self.last_focus.is_some_and(|focus| {
                self.speakers
                    .iter()
                    .any(|s| s.user == focus && s.gain > 0.0)
            })
        {
            self.focus_hold -= 1;
            self.last_focus
        } else {
            self.last_focus = None;
            self.focus_hold = 0;
            None
        };
        // Second pass: shape and sum. A voice muted for you (base gain 0)
        // is skipped entirely; its level was still learned above.
        let mut output = [[0.0; 2]; 960];
        for speaker in &mut self.speakers {
            let duck = if focus.is_some_and(|focus| focus != speaker.user) {
                DUCK_GAIN
            } else {
                1.0
            };
            speaker.chain.tick_duck(duck);
            if speaker.filled == 0 || speaker.gain == 0.0 {
                continue;
            }
            let mix = if plain {
                crate::receive_mix::UserReceiveMix::default()
            } else {
                receive.user(speaker.user)
            };
            let (filled, gain) = (speaker.filled, speaker.gain);
            speaker.chain.mix_into(
                &mut speaker.scratch,
                filled,
                &mut output,
                mix,
                receive.loudness,
                gain,
            );
        }
        if limit == 200 {
            for pair in &mut output {
                pair[0] = pair[0].clamp(-1.0, 1.0);
                pair[1] = pair[1].clamp(-1.0, 1.0);
            }
        }
        (active.then_some(output), heard)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opus2::{Application, Encoder};
    fn opus(frequency: f32) -> Vec<u8> {
        let mut encoder = Encoder::new(48_000, Channels::Mono, Application::Voip).unwrap();
        let pcm: Frame = std::array::from_fn(|i| (i as f32 * frequency).sin() * 0.2);
        let mut encoded = [0; 1275];
        let length = encoder.encode_float(&pcm, &mut encoded).unwrap();
        encoded[..length].to_vec()
    }
    #[test]
    fn a_full_mixer_makes_room_without_dropping_who_is_talking() {
        let full = MAX_PARTICIPANTS as u64 - 1;
        let mut mixer = Mixer::default();
        mixer.make_room(1);
        for user in 1..=full {
            mixer.announce(user, user as u32).unwrap();
        }
        // The first one talks.
        for sequence in 1..=6 {
            mixer.push(1, sequence, opus(0.05));
            mixer.pop();
        }
        assert_eq!(mixer.speaking().collect::<Vec<_>>(), [1]);
        assert!(mixer.announce(500, 500).is_err());
        mixer.make_room(2); // Known already: nobody leaves.
        assert_eq!(mixer.user(2), Some(2));
        for user in 500..900 {
            mixer.make_room(user);
            mixer.announce(user, user as u32).unwrap();
        }
        assert_eq!(mixer.user(1), Some(1));
        assert_eq!(mixer.user(899), Some(899));
        assert_eq!(mixer.speakers.len() as u64, full);
    }
    #[test]
    fn independent_streams_mix_on_one_clock_and_release_on_leave() {
        let mut together = Mixer::default();
        let mut alice = Mixer::default();
        let mut bob = Mixer::default();
        for (user, ssrc, single, frequency) in [(1, 11, &mut alice, 0.03), (2, 22, &mut bob, 0.08)]
        {
            together.announce(user, ssrc).unwrap();
            single.announce(user, ssrc).unwrap();
            // Same sequence from separate SSRCs must never collide or share decoder state.
            let packet = opus(frequency);
            together.push(ssrc, 7, packet.clone());
            single.push(ssrc, 7, packet);
        }
        assert!(together.announce(3, 11).is_err());
        for _ in 0..2 {
            assert!(together.pop().0.is_none());
            assert!(alice.pop().0.is_none());
            assert!(bob.pop().0.is_none());
        }
        let mixed = together.pop().0.unwrap();
        let a = alice.pop().0.unwrap();
        let b = bob.pop().0.unwrap();
        assert!(a.iter().any(|s| s.abs() > 0.01));
        assert!(b.iter().any(|s| s.abs() > 0.01));
        for i in 0..960 {
            assert!((mixed[i] - (a[i] + b[i]).clamp(-1.0, 1.0)).abs() < 0.0001);
        }
        together.remove(1);
        assert_eq!(together.user(11), None);
        together.clear();
        assert!(together.pop().0.is_none());
        for user in 3..(crate::crypto::MAX_PARTICIPANTS as u64 + 1) {
            together.announce(user, user as u32 + 100).unwrap();
        }
        assert!(together.announce(1000, 1100).is_err());
        assert_eq!(together.speakers.len(), crate::crypto::MAX_PARTICIPANTS - 1);

        {
            let mut mixer = Mixer::default();
            mixer.announce(1, 11).unwrap();
            mixer.announce(2, 22).unwrap();
            for (volumes, expected) in [
                (vec![], 0.3),
                (vec![(1, 0)], 0.2),
                (vec![(1, 50), (2, 200)], 0.45),
                (vec![(1, 200), (2, 0)], 0.2),
                (vec![(1, 0), (2, 0)], 0.0),
                (vec![(99, 0)], 0.3),
                (vec![(1, u16::MAX)], 0.4),
            ] {
                for speaker in &mut mixer.speakers {
                    speaker.pcm.fill(speaker.user as f32 * 0.1);
                    speaker.offset = 0;
                    speaker.length = 960;
                }
                let frame = mixer.pop_with_volumes(&volumes).0.unwrap();
                assert!(
                    frame
                        .iter()
                        .all(|sample| (*sample - expected).abs() < 0.0001)
                );
                assert_eq!(mixer.speaking().count(), 2);
            }
            for speaker in &mut mixer.speakers {
                speaker.pcm.fill(0.8);
                speaker.offset = 0;
            }
            assert!(
                mixer
                    .pop_with_volumes(&[(1, 200)])
                    .0
                    .unwrap()
                    .iter()
                    .all(|s| *s == 1.0)
            );
        }
    }
    #[test]
    fn short_packets_fill_realtime_ticks_without_silence_or_reorder_starvation() {
        for samples in [120, 240, 480, 960, 2880] {
            let mut mixer = Mixer::default();
            mixer.announce(1, 11).unwrap();
            let mut encoder = Encoder::new(48_000, Channels::Mono, Application::Audio).unwrap();
            let mut reference = Decoder::new(48_000, Channels::Mono).unwrap();
            let mut expected = std::collections::VecDeque::new();
            let mut sequence = 0;
            let mut played = 0;
            for tick in 0..18 {
                // Packets arrive at their actual duration, before the shared 20ms playout tick.
                let packets = if samples <= 960 {
                    960 / samples
                } else {
                    usize::from(tick % 3 == 0)
                };
                for _ in 0..packets {
                    let pcm: Vec<_> = (0..samples)
                        .map(|index| {
                            ((usize::from(sequence) * samples + index) as f32 * 0.037).sin() * 0.2
                        })
                        .collect();
                    let mut encoded = [0; 1275];
                    let len = encoder.encode_float(&pcm, &mut encoded).unwrap();
                    let packet = &encoded[..len];
                    let mut decoded = [0.0; 5760];
                    let length = reference.decode_float(packet, &mut decoded, false).unwrap();
                    assert_eq!(length, samples);
                    expected.extend(decoded[..length].iter().copied());
                    mixer.push(11, sequence, packet.to_vec());
                    sequence = sequence.wrapping_add(1);
                }
                if let Some(frame) = mixer.pop().0 {
                    played += 1;
                    for actual in frame {
                        let expected = expected
                            .pop_front()
                            .expect("playout cannot outrun received PCM");
                        assert!(
                            (actual - expected).abs() < 0.0001,
                            "duration={samples} tick={tick}"
                        );
                    }
                }
            }
            assert!(
                played >= 16,
                "duration={samples}: short packets must not starve"
            );
        }
    }

    #[test]
    fn packet_loss_preserves_short_and_long_packet_timing() {
        for samples in [240, 2880, 5760] {
            let mut mixer = Mixer::default();
            mixer.announce(1, 11).unwrap();
            let mut encoder = Encoder::new(48_000, Channels::Mono, Application::Audio).unwrap();
            encoder.set_bitrate(opus2::Bitrate::Bits(32_000)).unwrap();
            let mut reference = Decoder::new(48_000, Channels::Mono).unwrap();
            let mut expected = Vec::new();
            for sequence in 0..4 {
                let mut encoded = [0; 1275];
                let input: Vec<f32> = (0..samples.min(2880))
                    .map(|i| (i as f32 * 0.037).sin() * 0.2)
                    .collect();
                let mut len = encoder.encode_float(&input, &mut encoded).unwrap();
                if samples == 5760 {
                    // A valid 120ms Opus packet can aggregate two matching 60ms packets.
                    let packet = encoded[..len].to_vec();
                    len = opus2::Repacketizer::new()
                        .unwrap()
                        .combine(&[&packet, &packet], &mut encoded)
                        .unwrap();
                }
                let mut decoded = vec![0.0; samples];
                let packet = if sequence == 1 {
                    &[][..]
                } else {
                    &encoded[..len]
                };
                assert_eq!(
                    reference.decode_float(packet, &mut decoded, false).unwrap(),
                    samples
                );
                expected.extend(decoded);
                if sequence != 1 {
                    mixer.push(11, sequence, packet.to_vec());
                }
            }
            assert!(mixer.pop().0.is_none());
            assert!(mixer.pop().0.is_none());
            for expected in expected.as_chunks::<960>().0 {
                let frame = mixer.pop().0.expect("one 20ms frame per playout tick");
                for (actual, expected) in frame.iter().zip(expected) {
                    assert!(
                        (actual - expected).abs() < 0.0001,
                        "packet duration={samples}"
                    );
                }
            }
        }
    }

    fn feed(mixer: &mut Mixer, user: u64, frame: &Frame) {
        let speaker = mixer.speakers.iter_mut().find(|s| s.user == user).unwrap();
        speaker.pcm[..960].copy_from_slice(frame);
        speaker.offset = 0;
        speaker.length = 960;
    }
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

    #[test]
    fn recording_tap_sees_decoded_frame_before_gain() {
        // User 1 is muted for the listener (volume 0): the mix holds only
        // user 2, but the tap still gets user 1's raw decoded frame.
        let mut mixer = Mixer::default();
        mixer.announce(1, 11).unwrap();
        mixer.announce(2, 22).unwrap();
        feed(&mut mixer, 1, &[0.2; 960]);
        feed(&mut mixer, 2, &[-0.1; 960]);
        let mut tapped: Vec<(u64, f32)> = Vec::new();
        let (stereo, _) = mixer.pop_stereo_tap(
            &[(1, 0), (2, 100)],
            &ReceiveMix::default(),
            Some(&mut |user, frame| tapped.push((user, frame[0]))),
        );
        assert_eq!(tapped, vec![(1, 0.2), (2, -0.1)]);
        let stereo = stereo.unwrap();
        assert!(stereo.iter().all(|pair| (pair[0] + 0.1).abs() < 1e-7));
        // A silent tick taps nobody.
        tapped.clear();
        mixer.pop_stereo_tap(
            &[],
            &ReceiveMix::default(),
            Some(&mut |user, frame| tapped.push((user, frame[0]))),
        );
        assert!(tapped.is_empty());
    }

    #[test]
    fn nothing_chosen_is_the_old_mix_exactly() {
        // Default receive mixer: both sides identical, and the mono mix
        // is the old sum at each person's base gain, sample for sample.
        let mut mixer = Mixer::default();
        mixer.announce(1, 11).unwrap();
        mixer.announce(2, 22).unwrap();
        feed(&mut mixer, 1, &[0.2; 960]);
        feed(&mut mixer, 2, &[-0.1; 960]);
        let (stereo, _) = mixer.pop_stereo(&[(1, 50), (2, 150)], &ReceiveMix::default());
        let stereo = stereo.unwrap();
        assert!(
            stereo.iter().all(|pair| pair[0] == pair[1]),
            "centred exactly"
        );
        assert!(
            stereo
                .iter()
                .all(|pair| (pair[0] - (0.2 * 0.5 - 0.1 * 1.5)).abs() < 1e-7),
            "old sum at base gains: {:?}",
            stereo[0]
        );
        feed(&mut mixer, 1, &[0.2; 960]);
        feed(&mut mixer, 2, &[-0.1; 960]);
        let (mono, _) = mixer.pop_with_volumes(&[(1, 50), (2, 150)]);
        assert!(mono.unwrap().iter().all(|s| (s + 0.05).abs() < 1e-7));
    }

    #[test]
    fn smart_mix_ducks_the_others_while_the_focus_speaks_and_recovers() {
        use crate::receive_mix::UserReceiveMix;
        let _ = UserReceiveMix::default();
        let mut mixer = Mixer::default();
        mixer.announce(1, 11).unwrap();
        mixer.announce(2, 22).unwrap();
        let receive = ReceiveMix {
            smart: true,
            focus: Some(1),
            ..Default::default()
        };
        // The focus speaks (a quiet constant, so their own level is easy to
        // subtract); the other voice should sink by about 12 dB.
        let mut ducked = Vec::new();
        for n in 0..100 {
            feed(&mut mixer, 1, &[0.02; 960]);
            feed(&mut mixer, 2, &tone(300.0, -20.0, n * 960));
            let frame = mixer.pop_stereo(&[], &receive).0.unwrap();
            if n >= 50 {
                ducked.extend(frame.iter().map(|pair| pair[0] - 0.02));
            }
        }
        let ducked_db = rms_db(&ducked);
        assert!(
            ducked_db < -29.0,
            "ducked while the focus speaks: {ducked_db}"
        );
        // The focus stops: the other voice comes back up, smoothly.
        let mut levels = Vec::new();
        for n in 0..150 {
            let speaker = mixer.speakers.iter_mut().find(|s| s.user == 1).unwrap();
            speaker.offset = speaker.length;
            feed(&mut mixer, 2, &tone(300.0, -20.0, n * 960));
            let frame = mixer.pop_stereo(&[], &receive).0.unwrap();
            levels.push(rms_db(
                &frame.iter().map(|pair| pair[0]).collect::<Vec<_>>(),
            ));
        }
        assert!(levels[0] < -26.0, "no snap back: {}", levels[0]);
        let recovered = *levels.last().unwrap();
        assert!((recovered + 20.0).abs() < 1.0, "recovered: {recovered}");
        // Smart Mix off: nobody ducks, whoever speaks.
        let mut mixer = Mixer::default();
        mixer.announce(1, 11).unwrap();
        mixer.announce(2, 22).unwrap();
        let mut heard = Vec::new();
        for n in 0..50 {
            feed(&mut mixer, 1, &[0.02; 960]);
            feed(&mut mixer, 2, &tone(300.0, -20.0, n * 960));
            let frame = mixer.pop_stereo(&[], &ReceiveMix::default()).0.unwrap();
            heard.extend(frame.iter().map(|pair| pair[0] - 0.02));
        }
        assert!((rms_db(&heard) + 20.0).abs() < 0.5, "off means off");
    }

    #[test]
    fn pan_and_base_volume_win_over_loudness() {
        use crate::receive_mix::UserReceiveMix;
        let mut mixer = Mixer::default();
        mixer.announce(1, 11).unwrap();
        // Hard left, loudness on, but muted for you: still silence.
        let receive = ReceiveMix {
            loudness: true,
            users: vec![(
                1,
                UserReceiveMix {
                    pan: -1.0,
                    ..Default::default()
                },
            )],
            ..Default::default()
        };
        for n in 0..50 {
            feed(&mut mixer, 1, &tone(300.0, -32.0, n * 960));
            let frame = mixer.pop_stereo(&[(1, 0)], &receive).0.unwrap();
            assert!(
                frame.iter().all(|pair| pair == &[0.0, 0.0]),
                "local mute wins"
            );
        }
        // Unmuted at a saved 50%: loudness levels toward the target, then
        // the base gain halves it (-20 - 6 = -26 dBFS, +3 pan on the left).
        let mut heard = Vec::new();
        for n in 0..300 {
            feed(&mut mixer, 1, &tone(300.0, -32.0, n * 960));
            let frame = mixer.pop_stereo(&[(1, 50)], &receive).0.unwrap();
            if n >= 250 {
                heard.extend(frame);
            }
        }
        let left = rms_db(&heard.iter().map(|pair| pair[0]).collect::<Vec<_>>());
        let right = rms_db(&heard.iter().map(|pair| pair[1]).collect::<Vec<_>>());
        assert!(right < -80.0, "panned left: right {right}");
        assert!(
            (left - (-23.0)).abs() < 2.0,
            "target, halved, +3 pan: {left}"
        );
    }

    #[test]
    fn smart_mix_never_ducks_for_someone_you_cannot_hear() {
        // The chosen focus is muted for you: the other voice must not duck
        // behind a person you cannot hear.
        let mut mixer = Mixer::default();
        mixer.announce(1, 11).unwrap();
        mixer.announce(2, 22).unwrap();
        let receive = ReceiveMix {
            smart: true,
            focus: Some(1),
            ..Default::default()
        };
        let mut heard = Vec::new();
        for n in 0..80 {
            feed(&mut mixer, 1, &tone(200.0, -14.0, n * 960));
            feed(&mut mixer, 2, &tone(300.0, -20.0, n * 960));
            let frame = mixer.pop_stereo(&[(1, 0)], &receive).0.unwrap();
            if n >= 40 {
                heard.extend(frame.iter().map(|pair| pair[0]));
            }
        }
        assert!(
            (rms_db(&heard) + 20.0).abs() < 0.5,
            "muted focus ducks nobody: {}",
            rms_db(&heard)
        );
        // Automatic focus likewise skips the muted loud voice.
        let receive = ReceiveMix {
            smart: true,
            ..Default::default()
        };
        let mut heard = Vec::new();
        for n in 0..80 {
            feed(&mut mixer, 1, &tone(200.0, -14.0, n * 960));
            feed(&mut mixer, 2, &tone(300.0, -20.0, n * 960));
            let frame = mixer.pop_stereo(&[(1, 0)], &receive).0.unwrap();
            if n >= 40 {
                heard.extend(frame.iter().map(|pair| pair[0]));
            }
        }
        assert!(
            (rms_db(&heard) + 20.0).abs() < 0.5,
            "auto focus skips the muted: {}",
            rms_db(&heard)
        );
    }

    #[test]
    fn smart_mix_falls_back_when_the_chosen_focus_is_not_in_the_room() {
        // A room snapshot named user 99, who is not here: Smart Mix
        // follows the speaker instead of doing nothing.
        let mut mixer = Mixer::default();
        mixer.announce(1, 11).unwrap();
        mixer.announce(2, 22).unwrap();
        let receive = ReceiveMix {
            smart: true,
            focus: Some(99),
            ..Default::default()
        };
        let mut heard = Vec::new();
        for n in 0..100 {
            // User 1 is the loudest voice here, so automatic focus is theirs.
            feed(&mut mixer, 1, &[0.2; 960]);
            feed(&mut mixer, 2, &tone(300.0, -20.0, n * 960));
            let frame = mixer.pop_stereo(&[], &receive).0.unwrap();
            if n >= 50 {
                heard.extend(frame.iter().map(|pair| pair[0] - 0.2));
            }
        }
        assert!(
            rms_db(&heard) < -29.0,
            "the other voice ducks: {}",
            rms_db(&heard)
        );
    }

    #[test]
    fn smart_mix_holds_through_a_sentence_pause() {
        let mut mixer = Mixer::default();
        mixer.announce(1, 11).unwrap();
        mixer.announce(2, 22).unwrap();
        let receive = ReceiveMix {
            smart: true,
            focus: Some(1),
            ..Default::default()
        };
        for n in 0..60 {
            feed(&mut mixer, 1, &[0.02; 960]);
            feed(&mut mixer, 2, &tone(300.0, -20.0, n * 960));
            mixer.pop_stereo(&[], &receive).0.unwrap();
        }
        // The focus pauses: 300 ms in, the room is still ducked (no swell
        // between sentences); two seconds in, it has recovered.
        let mut levels = Vec::new();
        for n in 0..120 {
            let speaker = mixer.speakers.iter_mut().find(|s| s.user == 1).unwrap();
            speaker.offset = speaker.length;
            feed(&mut mixer, 2, &tone(300.0, -20.0, n * 960));
            let frame = mixer.pop_stereo(&[], &receive).0.unwrap();
            levels.push(rms_db(
                &frame.iter().map(|pair| pair[0]).collect::<Vec<_>>(),
            ));
        }
        assert!(
            levels[15] < -29.0,
            "still ducked in the pause: {}",
            levels[15]
        );
        assert!(
            (levels[119] + 20.0).abs() < 1.0,
            "recovered after: {}",
            levels[119]
        );
    }

    #[test]
    fn a_denoised_fan_does_not_take_the_smart_mix_focus() {
        use crate::receive_mix::UserReceiveMix;
        // User 2 is a loud fan with denoise on; user 1 is a quieter voice.
        // Ranked by raw level the fan would take the focus and duck the
        // voice; ranked as heard, the voice keeps it.
        let mut mixer = Mixer::default();
        mixer.announce(1, 11).unwrap();
        mixer.announce(2, 22).unwrap();
        let receive = ReceiveMix {
            smart: true,
            users: vec![(
                2,
                UserReceiveMix {
                    denoise: true,
                    ..Default::default()
                },
            )],
            ..Default::default()
        };
        let mut last = 0.0f32;
        let mut seed = 5u32;
        let mut noise = move || -> Frame {
            std::array::from_fn(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let white = 0.9 * ((seed >> 8) as f32 / 8_388_608.0 - 1.0);
                last += 0.08 * (white - last);
                last
            })
        };
        for n in 0..150 {
            feed(&mut mixer, 1, &tone(300.0, -22.0, n * 960));
            feed(&mut mixer, 2, &noise());
            mixer.pop_stereo(&[], &receive).0.unwrap();
        }
        let duck = |mixer: &Mixer, user: u64| {
            mixer
                .speakers
                .iter()
                .find(|s| s.user == user)
                .unwrap()
                .chain
                .duck_gain()
        };
        assert!(
            duck(&mixer, 1) > 0.9,
            "the voice is not ducked: {}",
            duck(&mixer, 1)
        );
        assert!(
            duck(&mixer, 2) < 0.4,
            "the fan ducks behind the voice: {}",
            duck(&mixer, 2)
        );
    }

    #[test]
    fn denoise_is_per_person() {
        use crate::receive_mix::UserReceiveMix;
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
            let mut mixer = Mixer::default();
            mixer.announce(1, 11).unwrap();
            let receive = ReceiveMix {
                users: vec![(
                    1,
                    UserReceiveMix {
                        denoise,
                        ..Default::default()
                    },
                )],
                ..Default::default()
            };
            let mut seed = 11;
            let mut heard = Vec::new();
            for n in 0..150 {
                feed(&mut mixer, 1, &noise(&mut seed));
                let frame = mixer.pop_stereo(&[], &receive).0.unwrap();
                if n >= 75 {
                    heard.extend(frame.iter().map(|pair| pair[0]));
                }
            }
            rms_db(&heard)
        };
        let (dry, clean) = (level(false), level(true));
        assert!(dry - clean > 8.0, "their noise cut: {dry} -> {clean}");
    }
}
