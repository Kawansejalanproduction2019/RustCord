//! VoiceEffects only changes the microphone. RustCord's Mic Test uses
//! the same signal path, so a call isn't needed to try the effects.

use crate::{Category, Plugin, PluginMeta, PluginSettings, SettingDef};

pub const ID: &str = "VoiceEffects";

// Texture ids passed to the voice crate; they mirror STYLE_* in
// crates/voice/src/effects.rs and must stay in step with it.
pub const STYLE_NONE: u8 = 0;
pub const STYLE_DEMON: u8 = 1;
pub const STYLE_UNDERWATER: u8 = 2;
pub const STYLE_MEGAPHONE: u8 = 3;
pub const STYLE_WHISPER: u8 = 4;
pub const STYLE_STADIUM: u8 = 5;
pub const STYLE_TELEPHONE: u8 = 6;
pub const STYLE_GHOST: u8 = 7;
pub const STYLE_HARMONY: u8 = 8;

pub struct VoiceEffects;

impl Plugin for VoiceEffects {
    fn meta(&self) -> PluginMeta {
        PluginMeta {
            id: ID,
            name: ID,
            authors: &["RustCord"],
            vencord_equivalent: None,
            default_enabled: false,
            category: Category::VoiceAndVideo,
            description: "Change your microphone sound, including Harmony: your voice with a major third and a perfect fifth sung under it. Listen with Mic Test in Voice & Video.",
        }
    }

    fn settings(&self) -> Vec<SettingDef> {
        vec![
            SettingDef::select(
                "preset",
                "Preset",
                "Choose Custom to use the controls below.",
                "custom",
                &[
                    ("custom", "Custom"),
                    ("deep", "Deep voice"),
                    ("bright", "Bright voice"),
                    ("chipmunk", "Chipmunk"),
                    ("demon", "Demon"),
                    ("underwater", "Underwater"),
                    ("megaphone", "Megaphone"),
                    ("whisper", "Whisper"),
                    ("stadium", "Stadium"),
                    ("telephone", "Telephone"),
                    ("ghost", "Ghost"),
                    ("harmony", "Harmony"),
                    ("robot", "Robot"),
                    ("radio", "Radio"),
                ],
            ),
            SettingDef::number("bass", "Bass (dB)", "", 0.0, -12.0, 12.0),
            SettingDef::number("middle", "Middle (dB)", "", 0.0, -12.0, 12.0),
            SettingDef::number("treble", "Treble (dB)", "", 0.0, -12.0, 12.0),
            SettingDef::number("pitch", "Pitch (semitones)", "", 0.0, -12.0, 12.0),
            SettingDef::number("echo", "Echo (%)", "", 0.0, 0.0, 100.0),
            SettingDef::bool("robot", "Robot", "", false),
            SettingDef::bool("radio", "Radio", "", false),
            SettingDef::select(
                "texture",
                "Texture",
                "Extra character layered over the Custom controls above.",
                "none",
                &[
                    ("none", "None"),
                    ("demon", "Demon"),
                    ("underwater", "Underwater"),
                    ("megaphone", "Megaphone"),
                    ("whisper", "Whisper"),
                    ("stadium", "Stadium"),
                    ("telephone", "Telephone"),
                    ("ghost", "Ghost"),
                    ("harmony", "Harmony"),
                ],
            ),
        ]
    }
}

#[derive(Default, Debug, PartialEq)]
pub struct Options {
    pub eq: [i8; 3],
    pub pitch: i8,
    pub echo: u8,
    pub robot: bool,
    pub radio: bool,
    pub style: u8,
}

/// Whether the Custom controls (EQ, pitch, echo, Robot, Radio, Texture)
/// are what [`options`] will use for this preset value. Every named preset
/// overrides them; Custom — and an unknown value, which `options` also
/// falls back to Custom for — leaves them in charge. The settings window
/// greys the controls out exactly when this is false.
pub fn preset_uses_custom_controls(preset: &str) -> bool {
    !matches!(
        preset,
        "deep" | "bright" | "chipmunk" | "demon" | "underwater" | "megaphone" | "whisper" | "stadium" | "telephone" | "ghost" | "harmony" | "robot" | "radio"
    )
}

fn texture(s: &PluginSettings) -> u8 {
    match s.text("texture").as_str() {
        "demon" => STYLE_DEMON,
        "underwater" => STYLE_UNDERWATER,
        "megaphone" => STYLE_MEGAPHONE,
        "whisper" => STYLE_WHISPER,
        "stadium" => STYLE_STADIUM,
        "telephone" => STYLE_TELEPHONE,
        "ghost" => STYLE_GHOST,
        "harmony" => STYLE_HARMONY,
        _ => STYLE_NONE,
    }
}

pub fn options(s: &PluginSettings) -> Options {
    let signed = |key| s.number(key).round().clamp(-12.0, 12.0) as i8;
    match s.text("preset").as_str() {
        "deep" => Options {
            eq: [4, 0, -2],
            pitch: -4,
            ..Default::default()
        },
        "bright" => Options {
            eq: [-2, 1, 3],
            pitch: 3,
            ..Default::default()
        },
        "chipmunk" => Options {
            eq: [-3, 0, 4],
            pitch: 8,
            ..Default::default()
        },
        "demon" => Options {
            eq: [5, 0, -3],
            pitch: -7,
            echo: 12,
            style: STYLE_DEMON,
            ..Default::default()
        },
        "underwater" => Options {
            eq: [3, -2, -6],
            pitch: -2,
            style: STYLE_UNDERWATER,
            ..Default::default()
        },
        "megaphone" => Options {
            eq: [0, 3, 0],
            echo: 10,
            style: STYLE_MEGAPHONE,
            ..Default::default()
        },
        "whisper" => Options {
            eq: [-4, 0, 4],
            pitch: 2,
            style: STYLE_WHISPER,
            ..Default::default()
        },
        "stadium" => Options {
            eq: [0, 0, 1],
            style: STYLE_STADIUM,
            ..Default::default()
        },
        "telephone" => Options {
            eq: [0, 2, 0],
            style: STYLE_TELEPHONE,
            ..Default::default()
        },
        "ghost" => Options {
            eq: [-2, 0, 2],
            pitch: 3,
            echo: 20,
            style: STYLE_GHOST,
            ..Default::default()
        },
        // Dry voice plus a major third and a perfect fifth sung under it.
        "harmony" => Options {
            style: STYLE_HARMONY,
            ..Default::default()
        },
        "robot" => Options {
            robot: true,
            echo: 18,
            ..Default::default()
        },
        "radio" => Options { radio: true, ..Default::default() },
        _ => Options {
            eq: [signed("bass"), signed("middle"), signed("treble")],
            pitch: signed("pitch"),
            echo: s.number("echo").round().clamp(0.0, 100.0) as u8,
            robot: s.bool("robot"),
            radio: s.bool("radio"),
            style: texture(s),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preset(name: &str) -> Options {
        let mut s = PluginSettings::new(VoiceEffects.settings(), Default::default());
        s.set("preset", crate::SettingValue::Text(name.into()));
        options(&s)
    }

    #[test]
    fn default_is_dry_and_presets_override_the_controls() {
        let mut s = PluginSettings::new(VoiceEffects.settings(), Default::default());
        assert_eq!(options(&s), Options::default());
        s.set("preset", crate::SettingValue::Text("deep".into()));
        assert_eq!(options(&s).pitch, -4);
    }

    #[test]
    fn existing_presets_keep_their_exact_parameters() {
        assert_eq!(
            preset("deep"),
            Options {
                eq: [4, 0, -2],
                pitch: -4,
                ..Default::default()
            }
        );
        assert_eq!(
            preset("bright"),
            Options {
                eq: [-2, 1, 3],
                pitch: 3,
                ..Default::default()
            }
        );
        assert_eq!(
            preset("robot"),
            Options {
                robot: true,
                echo: 18,
                ..Default::default()
            }
        );
        assert_eq!(preset("radio"), Options { radio: true, ..Default::default() });
        assert_eq!(preset("custom"), Options::default());
        // An unknown preset name falls back to the Custom controls.
        assert_eq!(preset("no-such-preset"), Options::default());
    }

    #[test]
    fn new_presets_map_to_their_parameters_and_textures() {
        assert_eq!(
            preset("chipmunk"),
            Options {
                eq: [-3, 0, 4],
                pitch: 8,
                ..Default::default()
            }
        );
        assert_eq!(
            preset("demon"),
            Options {
                eq: [5, 0, -3],
                pitch: -7,
                echo: 12,
                style: STYLE_DEMON,
                ..Default::default()
            }
        );
        assert_eq!(
            preset("underwater"),
            Options {
                eq: [3, -2, -6],
                pitch: -2,
                style: STYLE_UNDERWATER,
                ..Default::default()
            }
        );
        assert_eq!(
            preset("megaphone"),
            Options {
                eq: [0, 3, 0],
                echo: 10,
                style: STYLE_MEGAPHONE,
                ..Default::default()
            }
        );
        assert_eq!(
            preset("whisper"),
            Options {
                eq: [-4, 0, 4],
                pitch: 2,
                style: STYLE_WHISPER,
                ..Default::default()
            }
        );
        assert_eq!(
            preset("stadium"),
            Options {
                eq: [0, 0, 1],
                style: STYLE_STADIUM,
                ..Default::default()
            }
        );
        assert_eq!(
            preset("telephone"),
            Options {
                eq: [0, 2, 0],
                style: STYLE_TELEPHONE,
                ..Default::default()
            }
        );
        assert_eq!(
            preset("ghost"),
            Options {
                eq: [-2, 0, 2],
                pitch: 3,
                echo: 20,
                style: STYLE_GHOST,
                ..Default::default()
            }
        );
        assert_eq!(
            preset("harmony"),
            Options {
                style: STYLE_HARMONY,
                ..Default::default()
            }
        );
        // Texture ids are the wire format shared with the voice crate.
        assert_eq!(
            [
                STYLE_NONE,
                STYLE_DEMON,
                STYLE_UNDERWATER,
                STYLE_MEGAPHONE,
                STYLE_WHISPER,
                STYLE_STADIUM,
                STYLE_TELEPHONE,
                STYLE_GHOST,
                STYLE_HARMONY
            ],
            [0, 1, 2, 3, 4, 5, 6, 7, 8]
        );
    }

    #[test]
    fn only_named_presets_disable_the_custom_controls() {
        for preset in [
            "deep",
            "bright",
            "chipmunk",
            "demon",
            "underwater",
            "megaphone",
            "whisper",
            "stadium",
            "telephone",
            "ghost",
            "harmony",
            "robot",
            "radio",
        ] {
            assert!(!preset_uses_custom_controls(preset), "{preset}");
        }
        // Custom, and the unknown values options() falls back to Custom for.
        assert!(preset_uses_custom_controls("custom"));
        assert!(preset_uses_custom_controls("no-such-preset"));
        assert!(preset_uses_custom_controls(""));
    }

    #[test]
    fn custom_texture_layers_over_the_controls_but_presets_ignore_it() {
        let mut s = PluginSettings::new(VoiceEffects.settings(), Default::default());
        s.set("texture", crate::SettingValue::Text("ghost".into()));
        s.set("pitch", crate::SettingValue::Number(-3.0));
        assert_eq!(
            options(&s),
            Options {
                pitch: -3,
                style: STYLE_GHOST,
                ..Default::default()
            }
        );
        s.set("preset", crate::SettingValue::Text("deep".into()));
        assert_eq!(options(&s).style, STYLE_NONE);
        s.set("preset", crate::SettingValue::Text("custom".into()));
        s.set("texture", crate::SettingValue::Text("bogus".into()));
        assert_eq!(options(&s).style, STYLE_NONE);
    }
}
