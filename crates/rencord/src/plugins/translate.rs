//! Translate: Vencord's Translate, done on this PC. "Translate" on a
//! message's menu or hover bar shows its text in your language under the
//! original, so a message reads bilingually in place (a setting puts the
//! translation in the original's place instead, as Vencord does). RustCord
//! runs the translation itself, with Firefox's offline translation models:
//! no message is sent to a translation service, and each language's model
//! is downloaded once.
//!
//! Vencord's Auto Translate too: a button by the message box (a click opens
//! the languages, a right-click or Shift+click turns it on or off) and,
//! while it's on, your messages are translated before they're sent, with
//! what you typed kept visible until you send. The client does that part
//! (`ui/translate_send.rs`).
//!
//! Privacy gate: everything is off by default (the plugin, Auto Translate,
//! and the online services). Text is sent to an outside service only when
//! the user has both chosen the online engine and separately opted in to
//! sending text to MyMemory and Google, named as such in the setting.
//! Without that opt-in, [`online`] is false and every path translates on
//! this PC, whatever the engine setting says.

use crate::{ActionIcon, ActionOutcome, Category, Cx, MessageAction, Plugin, PluginMeta, PluginSettings, SettingDef};
use discord::model::Message;

pub struct Translate;

pub const ID: &str = "Translate";
/// The settings the message box's side reads.
pub const AUTO_TRANSLATE: &str = "auto_translate";
pub const CHAT_BAR_BUTTON: &str = "chat_bar_button";
pub const SEND_SOURCE: &str = "send_source";
pub const SEND_TARGET: &str = "send_target";
pub const ENGINE: &str = "engine";
/// The explicit opt-in to sending text to MyMemory and Google. Separate
/// from choosing the online engine, and off by default: without it, no
/// text leaves this PC.
pub const ONLINE_CONSENT: &str = "online_consent";
/// Keep what you typed visible while its translation is in the message box.
pub const SHOW_ORIGINAL: &str = "show_original";

/// The translation engines: Firefox's offline models (the default), or online
/// services, which cope better with slang but are sent the text.
pub const ENGINES: &[(&str, &str)] = &[("firefox", "Firefox (on this PC)"), ("online", "MyMemory and Google (online)")];

/// Whether the online services translate instead of the offline models.
/// This is the privacy gate every translation path goes through: the
/// online engine must be chosen *and* the user must have opted in to
/// sending text to MyMemory and Google ([`ONLINE_CONSENT`], off by
/// default). Choosing the engine alone sends nothing.
pub fn online(settings: &PluginSettings) -> bool {
    settings.text(ENGINE) == "online" && settings.bool(ONLINE_CONSENT)
}

/// Whether incoming messages show the translation under the original
/// (bilingual, in place) rather than in its place. On by default.
pub fn bilingual(settings: &PluginSettings) -> bool {
    settings.bool("below")
}

/// The outgoing preview while a translation waits in the message box: the
/// translation that will be sent, with what you typed kept visible under
/// it (when [`SHOW_ORIGINAL`] is on), so nothing goes out unseen.
pub fn outgoing_preview(settings: &PluginSettings, original: &str, translated: &str) -> String {
    if settings.bool(SHOW_ORIGINAL) && !original.trim().is_empty() && original != translated {
        format!("{translated}\n({original})")
    } else {
        translated.to_string()
    }
}

/// Every language there are models for: its tag and English name (from
/// `Intl.DisplayNames`), by name.
pub const LANGUAGES: &[(&str, &str)] = &[
    ("af", "Afrikaans"),
    ("sq", "Albanian"),
    ("ar", "Arabic"),
    ("az", "Azerbaijani"),
    ("bn", "Bangla"),
    ("eu", "Basque"),
    ("be", "Belarusian"),
    ("bs", "Bosnian"),
    ("bg", "Bulgarian"),
    ("ca", "Catalan"),
    ("zh-Hans", "Chinese, Simplified"),
    ("zh-Hant", "Chinese, Traditional"),
    ("hr", "Croatian"),
    ("cs", "Czech"),
    ("da", "Danish"),
    ("nl", "Dutch"),
    ("en", "English"),
    ("et", "Estonian"),
    ("tl", "Filipino"),
    ("fi", "Finnish"),
    ("fr", "French"),
    ("gl", "Galician"),
    ("de", "German"),
    ("el", "Greek"),
    ("gu", "Gujarati"),
    ("he", "Hebrew"),
    ("hi", "Hindi"),
    ("hu", "Hungarian"),
    ("is", "Icelandic"),
    ("id", "Indonesian"),
    ("it", "Italian"),
    ("ja", "Japanese"),
    ("kn", "Kannada"),
    ("ko", "Korean"),
    ("lv", "Latvian"),
    ("lt", "Lithuanian"),
    ("ms", "Malay"),
    ("ml", "Malayalam"),
    ("mr", "Marathi"),
    ("nb", "Norwegian Bokmål"),
    ("fa", "Persian"),
    ("pl", "Polish"),
    ("pt", "Portuguese"),
    ("ro", "Romanian"),
    ("ru", "Russian"),
    ("sr", "Serbian"),
    ("sk", "Slovak"),
    ("sl", "Slovenian"),
    ("es", "Spanish"),
    ("sv", "Swedish"),
    ("ta", "Tamil"),
    ("te", "Telugu"),
    ("th", "Thai"),
    ("tr", "Turkish"),
    ("uk", "Ukrainian"),
    ("ur", "Urdu"),
    ("ug", "Uyghur"),
    ("vi", "Vietnamese"),
];

/// The "Translate into" choices: RustCord's language, then every language.
pub static TARGETS: [(&str, &str); LANGUAGES.len() + 1] = with_first(("auto", "RustCord's language"));
/// The "Translate from" choices: whatever the message is in, then every language.
pub static SOURCES: [(&str, &str); LANGUAGES.len() + 1] = with_first(("auto", "Detect the language"));

const fn with_first(first: (&'static str, &'static str)) -> [(&'static str, &'static str); LANGUAGES.len() + 1] {
    let mut out = [first; LANGUAGES.len() + 1];
    let mut i = 0;
    while i < LANGUAGES.len() {
        out[i + 1] = LANGUAGES[i];
        i += 1;
    }
    out
}

/// A setting's language: one of [`LANGUAGES`], `None` for "auto" (and for
/// anything else, like an old free-text setting that isn't a tag).
fn language(setting: &str) -> Option<String> {
    let setting = setting.trim();
    LANGUAGES.iter().find(|(tag, _)| tag.eq_ignore_ascii_case(setting)).map(|(tag, _)| tag.to_string())
}

/// Auto Translate's languages: what your messages are in (`None`: detect
/// it) and what they're translated into (English, as Vencord's, unless set).
pub fn send_languages(settings: &PluginSettings) -> (Option<String>, String) {
    (language(&settings.text(SEND_SOURCE)), language(&settings.text(SEND_TARGET)).unwrap_or_else(|| "en".into()))
}

impl Plugin for Translate {
    fn meta(&self) -> PluginMeta {
        PluginMeta {
            id: ID,
            name: "Translate",
            description: "Adds \"Translate\" to messages: their text in your language under the original, so messages read bilingually in place. With Auto Translate, your own messages are translated before they're sent, with what you typed kept visible. It's translated on this PC with Firefox's offline models, so no message is sent anywhere; each language is downloaded once (about 25 MB). MyMemory and Google know more slang, but text is sent to them only if you choose that engine and separately opt in to sending text to them.",
            authors: &["RustCord", "MidnightKingg"],
            vencord_equivalent: Some("Translate"),
            default_enabled: false,
            category: Category::Chat,
        }
    }

    fn settings(&self) -> Vec<SettingDef> {
        vec![
            SettingDef::select(
                ENGINE,
                "Translation engine",
                "Firefox's models work on this PC, so no message is sent anywhere. MyMemory and Google know more slang and abbreviations, but every text you translate is sent to them: other people's messages, and with Auto Translate your own before you send them. The online engine only works with the opt-in below turned on.",
                "firefox",
                ENGINES,
            ),
            SettingDef::bool(
                ONLINE_CONSENT,
                "Send text to MyMemory and Google",
                "Opt in to sending translated text to MyMemory and Google, the outside services named in the engine above. Off (the default), nothing is sent to them even if the online engine is chosen: everything is translated on this PC. On, every text you translate goes to MyMemory, and to Google for what MyMemory can't do.",
                false,
            ),
            SettingDef::select("target", "Translate into", "The language messages are translated into.", "auto", &TARGETS),
            SettingDef::select(
                "source",
                "Translate from",
                "The language messages are in. Detecting it can mistake a very short message for another language.",
                "auto",
                &SOURCES,
            ),
            SettingDef::bool(
                "below",
                "Show messages bilingually",
                "Keep the original text and show the translation under it, in place, so the message reads in both languages. Off, the translation takes the text's place, marked as translated, until you show the original again.",
                true,
            ),
            SettingDef::bool(
                AUTO_TRANSLATE,
                "Auto Translate",
                "Translate your messages before they're sent: Enter puts the translation in the message box, and Enter again sends it. Right-click or Shift+click the translate button by the message box to turn this on or off.",
                false,
            ),
            SettingDef::select(SEND_TARGET, "Translate my messages into", "The language Auto Translate puts your messages in.", "en", LANGUAGES),
            SettingDef::select(
                SEND_SOURCE,
                "Translate my messages from",
                "The language you write in. Detecting it can mistake a very short message for another language.",
                "auto",
                &SOURCES,
            ),
            SettingDef::bool(
                SHOW_ORIGINAL,
                "Keep what you typed visible",
                "While Auto Translate puts a translation in the message box, what you typed stays visible with it until you send, so you can check both. Off, only the translation shows (Undo still puts your text back).",
                true,
            ),
            SettingDef::bool(
                CHAT_BAR_BUTTON,
                "Show the translate button in the message box",
                "A click opens these languages; a right-click or Shift+click turns Auto Translate on or off.",
                true,
            ),
        ]
    }

    fn message_actions(&self, _cx: &Cx, msg: &Message) -> Vec<MessageAction> {
        if msg.content.trim().is_empty() {
            return Vec::new();
        }
        vec![MessageAction {
            id: "translate",
            label: "Translate".into(),
            danger: false,
            hover_bar: Some(ActionIcon::Translate),
        }]
    }

    fn run_message_action(&mut self, cx: &Cx, action: &str, msg: &mut Message) -> ActionOutcome {
        if action != "translate" || msg.content.trim().is_empty() {
            return ActionOutcome::Nothing;
        }
        ActionOutcome::Translate {
            from: language(&cx.settings.text("source")),
            to: language(&cx.settings.text("target")),
            below: bilingual(&cx.settings),
            online: online(&cx.settings),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_name_a_language_or_auto() {
        assert_eq!(language("pt"), Some("pt".into()));
        assert_eq!(language(" ZH-hant "), Some("zh-Hant".into()), "the tag as the models spell it");
        assert_eq!(language("auto"), None);
        assert_eq!(language("en&x=1"), None, "an old free-text setting that isn't a tag");
        assert_eq!(TARGETS[0].0, "auto");
        assert_eq!(&TARGETS[1..], LANGUAGES);
    }

    #[test]
    fn your_messages_go_into_english_unless_set() {
        let mut settings = PluginSettings::new(Translate.settings(), Default::default());
        assert_eq!(send_languages(&settings), (None, "en".to_string()));
        assert!(!settings.bool(AUTO_TRANSLATE), "off until it's turned on");
        assert!(settings.bool(CHAT_BAR_BUTTON));
        settings.set(SEND_TARGET, crate::SettingValue::Text("fr".into()));
        settings.set(SEND_SOURCE, crate::SettingValue::Text("pt".into()));
        assert_eq!(send_languages(&settings), (Some("pt".to_string()), "fr".to_string()));
    }

    fn settings() -> PluginSettings {
        PluginSettings::new(Translate.settings(), Default::default())
    }

    #[test]
    fn nothing_is_sent_to_a_service_without_the_named_opt_in() {
        // Default: plugin off, Auto Translate off, consent off, offline.
        assert!(!Translate.meta().default_enabled, "plugin off by default");
        let mut s = settings();
        assert!(!s.bool(AUTO_TRANSLATE));
        assert!(!s.bool(ONLINE_CONSENT), "consent off by default");
        assert!(!online(&s), "offline by default");
        // Choosing the online engine alone sends nothing.
        s.set(ENGINE, crate::SettingValue::Text("online".into()));
        assert!(!online(&s), "engine chosen, no opt-in: still on this PC");
        // Opting in alone, with the offline engine, sends nothing either.
        s.set(ENGINE, crate::SettingValue::Text("firefox".into()));
        s.set(ONLINE_CONSENT, crate::SettingValue::Bool(true));
        assert!(!online(&s), "opt-in without the online engine: offline");
        // Only both together open the gate.
        s.set(ENGINE, crate::SettingValue::Text("online".into()));
        assert!(online(&s), "engine and opt-in: MyMemory and Google may be sent text");
        // Withdrawing the opt-in closes it again at once.
        s.set(ONLINE_CONSENT, crate::SettingValue::Bool(false));
        assert!(!online(&s));
        // The opt-in names the services it sends text to.
        let def = Translate.settings().into_iter().find(|d| d.key == ONLINE_CONSENT).unwrap();
        assert!(def.label.contains("MyMemory") && def.label.contains("Google"), "{}", def.label);
        assert!(def.description.contains("MyMemory") && def.description.contains("Google"));
    }

    #[test]
    fn incoming_messages_are_bilingual_by_default_and_never_online_by_default() {
        let mut s = settings();
        assert!(bilingual(&s), "original and translation together, in place");
        let cx = Cx { me: None, settings: &s };
        let mut msg = Message {
            content: "bonjour tout le monde".into(),
            ..Default::default()
        };
        match Translate.run_message_action(&cx, "translate", &mut msg) {
            ActionOutcome::Translate { below, online, .. } => {
                assert!(below, "bilingual in place");
                assert!(!online, "translated on this PC");
            }
            other => panic!("expected Translate, got {other:?}"),
        }
        s.set("below", crate::SettingValue::Bool(false));
        assert!(!bilingual(&s), "the user can still choose replacement");
    }

    #[test]
    fn typed_indonesian_goes_out_as_english_with_the_original_visible() {
        let mut s = settings();
        // Auto Translate's defaults: detect what you type (Indonesian
        // included), send English.
        assert_eq!(send_languages(&s), (None, "en".to_string()));
        assert_eq!(language("id"), Some("id".into()));
        s.set(SEND_SOURCE, crate::SettingValue::Text("id".into()));
        assert_eq!(send_languages(&s), (Some("id".into()), "en".to_string()));
        // The preview keeps the typed original visible under the English.
        assert!(s.bool(SHOW_ORIGINAL), "original visible by default");
        assert_eq!(outgoing_preview(&s, "sampai jumpa besok", "see you tomorrow"), "see you tomorrow\n(sampai jumpa besok)");
        s.set(SHOW_ORIGINAL, crate::SettingValue::Bool(false));
        assert_eq!(outgoing_preview(&s, "sampai jumpa besok", "see you tomorrow"), "see you tomorrow");
    }
}
