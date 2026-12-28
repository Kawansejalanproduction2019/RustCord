//! Session-scoped external plugins. Discovery never opens a module.
//!
//! API v1 guests filter outgoing text. API v2 guests declare permissions and
//! settings in their manifest and may also decorate voice participants: the
//! host writes a JSON request at offset 0, the guest returns
//! `(offset << 32) | len` of a JSON response, or 0 for "no opinion". A hook
//! the manifest did not declare is never called, and every failure falls
//! back to core behaviour.
#[cfg(test)]
mod tests;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, Metadata},
    io::Read,
    panic::{catch_unwind, AssertUnwindSafe},
    path::{Path, PathBuf},
};
use wasmi::{
    Config, EnforcedLimits, Engine, Linker, Memory, Module, Store, StoreLimits, StoreLimitsBuilder,
    TypedFunc,
};

const MANIFEST: usize = 64 * 1024;
const MODULE: usize = 1024 * 1024;
const MEMORY: usize = 16 * 1024 * 1024;
const BUDGET: usize = 64 * 1024 * 1024;
const TEXT: usize = 16 * 1024;
/// Per call. 100,000 was too small for the API's own example: the
/// bundled Voice Tags plugin burned 95,000 fuel on a 355-byte synthetic
/// request and ran out on a realistic 498-byte one (long snowflakes, a
/// real badge URL), so it disabled itself in a real voice list. 400,000
/// leaves that request several times over; a guest burning all of it
/// costs about a millisecond (measured: 10M fuel of tight loop in
/// 33 ms), so even a roomful of participants stays a small slice of a
/// core, and answers are cached between elapsed-second changes.
const FUEL: u64 = 400_000;
/// Decoration answers are cached by exact request, so a voice row redrawn
/// every frame only re-asks the guest when something in the request changed
/// (the elapsed second included, which makes labels tick once a second).
const CACHE: usize = 1024;
const MAX_CHIPS: usize = 2;
const MAX_TOTAL_CHIPS: usize = 4;

/// Voice Tags ships inside RustCord, so it is in Your Plugins with no
/// folder to copy: the same manifest and module as the importable example
/// in `examples/plugins/voice-tags`, embedded at build time. It is off by
/// default like every external plugin, and a copy the user put in the
/// plugins folder themselves wins over this one (see [`External::reload`]).
const BUNDLED_MANIFEST: &[u8] =
    include_bytes!("../../../examples/plugins/voice-tags/manifest.json");
const BUNDLED_WASM: &[u8] = include_bytes!("../../../examples/plugins/voice-tags/plugin.wasm");
/// The id in that manifest, checked against it by a test.
const BUNDLED_ID: &str = "voice-tags";

fn plain(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return false;
        } // Includes junctions.
    }
    !meta.is_symlink()
}

fn directory(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|m| plain(&m) && m.is_dir())
}

fn read(folder: &Path, name: &str, max: usize) -> Option<Vec<u8>> {
    if !directory(folder.parent()?) || !directory(folder) {
        return None;
    }
    let path = folder.join(name);
    let regular = |m: Metadata| plain(&m) && m.is_file() && m.len() <= max as u64;
    if !regular(path.symlink_metadata().ok()?) {
        return None;
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x00200000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let file = options.open(path).ok()?;
    if !regular(file.metadata().ok()?) {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(max as u64 + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() <= max).then_some(bytes)
}

/// What an external plugin is allowed to do. The set is closed: a manifest
/// naming anything else is rejected at scan, so the enable screen can never
/// promise less than the plugin may do. Only permissions with a working
/// hook in this build are accepted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Permission {
    /// API v1 behaviour: read and rewrite outgoing text.
    TextOutgoing,
    /// See voice participants and add a chip or label beside their name.
    DecorateVoice,
}

impl Permission {
    fn parse(name: &str) -> Option<Self> {
        match name {
            "text.outgoing" => Some(Self::TextOutgoing),
            "decorate.voice" => Some(Self::DecorateVoice),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::TextOutgoing => "text.outgoing",
            Self::DecorateVoice => "decorate.voice",
        }
    }

    /// What the enable screen says, in plain language, beside the SHA-256.
    pub fn plain_language(&self) -> &'static str {
        match self {
            Self::TextOutgoing => {
                "Can read and change messages you send or edit, including private messages."
            }
            Self::DecorateVoice => {
                "Can see who is in a voice channel, their names and server tags, \
                 and how long they have been there when RustCord saw them join, \
                 and can add a small chip or label beside their name. It cannot \
                 see message text."
            }
        }
    }
}

/// A setting an API v2 manifest declares. The host renders it, stores the
/// value, and passes current values in every hook request.
#[derive(Clone, Debug, PartialEq)]
pub struct ExternalSetting {
    pub key: String,
    pub label: String,
    pub description: String,
    pub kind: ExternalSettingKind,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ExternalSettingKind {
    Bool { default: bool },
    Text { default: String },
    Number { default: f64, min: f64, max: f64 },
    /// Stored as the option's value string.
    Select { default: String, options: Vec<(String, String)> },
}

impl ExternalSetting {
    pub fn default_value(&self) -> crate::SettingValue {
        match &self.kind {
            ExternalSettingKind::Bool { default } => crate::SettingValue::Bool(*default),
            ExternalSettingKind::Text { default } => crate::SettingValue::Text(default.clone()),
            ExternalSettingKind::Number { default, .. } => crate::SettingValue::Number(*default),
            ExternalSettingKind::Select { default, .. } => {
                crate::SettingValue::Text(default.clone())
            }
        }
    }

    /// Whether `value` fits this setting, clamped where that is safe.
    fn accept(&self, value: &crate::SettingValue) -> Option<crate::SettingValue> {
        use crate::SettingValue as V;
        match (&self.kind, value) {
            (ExternalSettingKind::Bool { .. }, V::Bool(b)) => Some(V::Bool(*b)),
            (ExternalSettingKind::Text { .. }, V::Text(s)) if s.chars().count() <= 512 => {
                Some(V::Text(s.clone()))
            }
            (ExternalSettingKind::Number { min, max, .. }, V::Number(n)) if n.is_finite() => {
                Some(V::Number(n.clamp(*min, *max)))
            }
            (ExternalSettingKind::Select { options, .. }, V::Text(s))
                if options.iter().any(|(v, _)| v == s) =>
            {
                Some(V::Text(s.clone()))
            }
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct ManifestInfo {
    id: String,
    name: String,
    description: String,
    permissions: Vec<Permission>,
    settings: Vec<ExternalSetting>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawManifest {
    api_version: u32,
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    permissions: Option<Vec<String>>,
    #[serde(default)]
    settings: Option<Vec<RawSetting>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSetting {
    key: String,
    label: String,
    #[serde(default)]
    description: Option<String>,
    kind: String,
    #[serde(default)]
    default: Option<Value>,
    #[serde(default)]
    min: Option<f64>,
    #[serde(default)]
    max: Option<f64>,
    #[serde(default)]
    options: Option<Vec<RawOption>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawOption {
    value: String,
    label: String,
}

fn valid_id(id: &str) -> bool {
    (1..=48).contains(&id.len())
        && id
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'_'))
}

/// A short human string from a manifest or a guest: bounded, no controls.
fn clean(text: &str, max_chars: usize) -> bool {
    !text.trim().is_empty()
        && text.chars().count() <= max_chars
        && !text.chars().any(char::is_control)
}

fn parse_setting(raw: RawSetting) -> Option<ExternalSetting> {
    if !valid_id(&raw.key) || !clean(&raw.label, 64) {
        return None;
    }
    let description = raw.description.unwrap_or_default();
    if description.chars().count() > 280 || description.chars().any(char::is_control) {
        return None;
    }
    let kind = match raw.kind.as_str() {
        "bool" if raw.min.is_none() && raw.max.is_none() && raw.options.is_none() => {
            let default = match raw.default {
                None => false,
                Some(Value::Bool(b)) => b,
                Some(_) => return None,
            };
            ExternalSettingKind::Bool { default }
        }
        "text" if raw.min.is_none() && raw.max.is_none() && raw.options.is_none() => {
            let default = match raw.default {
                None => String::new(),
                Some(Value::String(s)) if s.chars().count() <= 512 => s,
                Some(_) => return None,
            };
            ExternalSettingKind::Text { default }
        }
        "number" if raw.options.is_none() => {
            let (min, max) = (raw.min?, raw.max?);
            if !min.is_finite() || !max.is_finite() || min > max {
                return None;
            }
            let default = match raw.default {
                None => min,
                Some(Value::Number(n)) => n.as_f64()?,
                Some(_) => return None,
            };
            if !default.is_finite() || !(min..=max).contains(&default) {
                return None;
            }
            ExternalSettingKind::Number { default, min, max }
        }
        "select" if raw.min.is_none() && raw.max.is_none() => {
            let raw_options = raw.options?;
            if raw_options.is_empty() || raw_options.len() > 16 {
                return None;
            }
            let mut options: Vec<(String, String)> = Vec::new();
            for option in raw_options {
                if option.value.is_empty()
                    || option.value.chars().count() > 64
                    || option.value.chars().any(char::is_control)
                    || !clean(&option.label, 64)
                    || options.iter().any(|(v, _)| *v == option.value)
                {
                    return None;
                }
                options.push((option.value, option.label));
            }
            let default = match raw.default {
                Some(Value::String(s)) if options.iter().any(|(v, _)| *v == s) => s,
                _ => return None,
            };
            ExternalSettingKind::Select { default, options }
        }
        _ => return None,
    };
    Some(ExternalSetting {
        key: raw.key,
        label: raw.label,
        description,
        kind,
    })
}

fn parse_manifest(bytes: &[u8]) -> Option<ManifestInfo> {
    let raw: RawManifest = serde_json::from_slice(bytes).ok()?;
    if !valid_id(&raw.id) {
        return None;
    }
    match raw.api_version {
        // Version 1 is exactly the two original fields; its one permission
        // is the outgoing-text filter it has always been.
        1 => {
            if raw.name.is_some()
                || raw.description.is_some()
                || raw.permissions.is_some()
                || raw.settings.is_some()
            {
                return None;
            }
            Some(ManifestInfo {
                name: raw.id.clone(),
                id: raw.id,
                description: String::new(),
                permissions: vec![Permission::TextOutgoing],
                settings: Vec::new(),
            })
        }
        2 => {
            let name = raw.name?;
            if !clean(&name, 64) {
                return None;
            }
            let description = raw.description.unwrap_or_default();
            if description.chars().count() > 280
                || description.chars().any(char::is_control)
            {
                return None;
            }
            let declared = raw.permissions?;
            if declared.is_empty() || declared.len() > 8 {
                return None;
            }
            let mut permissions: Vec<Permission> = Vec::new();
            for name in &declared {
                let permission = Permission::parse(name)?;
                if permissions.contains(&permission) {
                    return None;
                }
                permissions.push(permission);
            }
            let raw_settings = raw.settings.unwrap_or_default();
            if raw_settings.len() > 16 {
                return None;
            }
            let mut settings: Vec<ExternalSetting> = Vec::new();
            for raw_setting in raw_settings {
                let setting = parse_setting(raw_setting)?;
                if settings.iter().any(|s| s.key == setting.key) {
                    return None;
                }
                settings.push(setting);
            }
            Some(ManifestInfo {
                id: raw.id,
                name,
                description,
                permissions,
                settings,
            })
        }
        _ => None,
    }
}

fn manifest(folder: &Path) -> Option<ManifestInfo> {
    parse_manifest(&read(folder, "manifest.json", MANIFEST)?)
}

/// The colour family a chip or label is drawn in. The host owns the actual
/// colours, so a plugin cannot paint over the interface.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tone {
    #[default]
    Neutral,
    Accent,
    Danger,
}

/// One small chip beside a name, drawn by the host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chip {
    pub text: String,
    /// An https badge picture, drawn at 12 px before the text.
    pub badge: Option<String>,
    pub tone: Tone,
    pub tooltip: Option<String>,
}

/// What a plugin said about the elapsed-time label. `Core` leaves the
/// built-in label alone; `Hidden` is an explicit `"label": null`, which is
/// how a plugin's own "show elapsed time" setting can turn it off. With no
/// plugin, or a failing one, the core label always shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum LabelDecision {
    #[default]
    Core,
    Hidden,
    Text(String, Tone),
}

/// A plugin's answer for one voice participant. Chips are added beside the
/// core server-tag chip (a chip repeating the worn tag replaces it, so it
/// is never drawn twice); they can never remove it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VoiceDecoration {
    pub chips: Vec<Chip>,
    pub label: LabelDecision,
}

/// The worn server tag, as handed to a decoration plugin.
#[derive(Clone, Debug)]
pub struct ServerTagInfo {
    pub tag: String,
    pub badge: Option<String>,
    pub guild_id: Option<String>,
}

/// The participant a decoration plugin is asked about. IDs are decimal
/// strings: snowflakes exceed f64 integer precision.
#[derive(Clone, Debug)]
pub struct VoiceParticipantRequest {
    pub channel_id: String,
    pub guild_id: Option<String>,
    pub user_id: String,
    pub username: String,
    pub global_name: Option<String>,
    pub bot: bool,
    pub server_tag: Option<ServerTagInfo>,
    pub muted: bool,
    pub deafened: bool,
    pub streaming: bool,
    pub video: bool,
    /// Seconds since they joined this channel, where RustCord knows the
    /// join: observed live, or observed in an earlier run, restored, and
    /// confirmed by a snapshot still listing them in this channel.
    /// `None` (JSON `null`) for someone in the initial snapshot with no
    /// such restored time: Discord sends no join time, so theirs is
    /// unknown and no timer may be shown rather than a made-up one.
    pub elapsed_secs: Option<u64>,
    pub is_me: bool,
}

fn voice_request_json(
    request: &VoiceParticipantRequest,
    settings: &BTreeMap<String, crate::SettingValue>,
    declared: &[ExternalSetting],
) -> String {
    // Only declared settings travel, with defaults filled in, so a plugin
    // never sees values it did not ask for.
    let mut values = serde_json::Map::new();
    for setting in declared {
        let value = settings
            .get(&setting.key)
            .cloned()
            .unwrap_or_else(|| setting.default_value());
        let value = match value {
            crate::SettingValue::Bool(b) => json!(b),
            crate::SettingValue::Number(n) => json!(n),
            crate::SettingValue::Text(s) => json!(s),
        };
        values.insert(setting.key.clone(), value);
    }
    json!({
        "channel_id": request.channel_id,
        "guild_id": request.guild_id,
        "user": {
            "id": request.user_id,
            "username": request.username,
            "global_name": request.global_name,
            "bot": request.bot,
            "server_tag": request.server_tag.as_ref().map(|tag| json!({
                "tag": tag.tag,
                "badge": tag.badge,
                "guild_id": tag.guild_id,
            })),
        },
        "flags": {
            "muted": request.muted,
            "deafened": request.deafened,
            "streaming": request.streaming,
            "video": request.video,
        },
        "elapsed_secs": request.elapsed_secs,
        "is_me": request.is_me,
        "settings": values,
    })
    .to_string()
}

fn parse_tone(value: Option<&Value>, label: bool) -> Option<Tone> {
    match value {
        None => Some(Tone::Neutral),
        Some(Value::String(s)) => match s.as_str() {
            "neutral" => Some(Tone::Neutral),
            "muted" if label => Some(Tone::Neutral),
            "accent" => Some(Tone::Accent),
            "danger" => Some(Tone::Danger),
            _ => None,
        },
        Some(_) => None,
    }
}

fn valid_badge(badge: &str) -> bool {
    badge.len() <= 512
        && badge
            .strip_prefix("https://")
            .is_some_and(|rest| {
                !rest.is_empty()
                    && !rest.starts_with(['/', '?', '#'])
                    && !rest.chars().any(|c| c.is_control() || c.is_whitespace())
            })
}

/// A guest's decoration answer, checked field by field. Anything outside
/// the declared shape is malformed and counts as a failure; unknown fields
/// are ignored so the answer can grow without breaking older hosts.
fn parse_decoration(text: &str) -> Option<VoiceDecoration> {
    let value: Value = serde_json::from_str(text).ok()?;
    let object = value.as_object()?;
    let mut decoration = VoiceDecoration::default();
    if let Some(chips) = object.get("chips") {
        let chips = chips.as_array()?;
        if chips.len() > MAX_CHIPS {
            return None;
        }
        for chip in chips {
            let chip = chip.as_object()?;
            let text = chip.get("text")?.as_str()?;
            if !clean(text, 12) {
                return None;
            }
            let badge = match chip.get("badge") {
                None | Some(Value::Null) => None,
                Some(Value::String(badge)) if valid_badge(badge) => Some(badge.clone()),
                Some(_) => return None,
            };
            let tooltip = match chip.get("tooltip") {
                None | Some(Value::Null) => None,
                Some(Value::String(tip)) if tip.is_empty() => None,
                Some(Value::String(tip)) if clean(tip, 80) => Some(tip.clone()),
                Some(_) => return None,
            };
            decoration.chips.push(Chip {
                text: text.to_string(),
                badge,
                tone: parse_tone(chip.get("tone"), false)?,
                tooltip,
            });
        }
    }
    if let Some(label) = object.get("label") {
        decoration.label = match label {
            Value::Null => LabelDecision::Hidden,
            Value::String(text) if clean(text, 16) => {
                LabelDecision::Text(text.clone(), parse_tone(object.get("label_tone"), true)?)
            }
            _ => return None,
        };
    }
    Some(decoration)
}

#[derive(Default)]
pub struct External {
    entries: Vec<Entry>,
    active: usize,
    notice: bool,
    pub scanned: bool,
    cache: HashMap<(String, String), Option<VoiceDecoration>>,
}

pub struct Entry {
    pub id: String,
    folder: PathBuf,
    /// The copy embedded in RustCord, not a folder in the plugins folder.
    bundled: bool,
    declared: ManifestInfo,
    values: BTreeMap<String, crate::SettingValue>,
    pub hash: Option<String>,
    pub pending: bool,
    pub failed: bool,
    /// Why the last enable or call failed, in plain words for the
    /// plugin page; `None` until something has.
    last_error: Option<&'static str>,
    pub used: crate::Used,
    guest: Option<Box<Guest>>,
}

impl Entry {
    /// Whether this is the copy embedded in RustCord rather than a folder
    /// the user added to the plugins folder.
    pub fn bundled(&self) -> bool {
        self.bundled
    }

    pub fn enabled(&self) -> bool {
        self.guest.is_some()
    }

    /// Why the last enable or call failed, if one has.
    pub fn last_error(&self) -> Option<&'static str> {
        self.last_error
    }

    /// The name the manifest gives the plugin (its id, for version 1).
    pub fn name(&self) -> &str {
        &self.declared.name
    }

    pub fn description(&self) -> &str {
        &self.declared.description
    }

    pub fn permissions(&self) -> &[Permission] {
        &self.declared.permissions
    }

    pub fn settings(&self) -> &[ExternalSetting] {
        &self.declared.settings
    }

    pub fn setting_value(&self, setting: &ExternalSetting) -> crate::SettingValue {
        self.values
            .get(&setting.key)
            .cloned()
            .unwrap_or_else(|| setting.default_value())
    }

    /// Everything the enable screen must say about this plugin, in plain
    /// language, beside its SHA-256. Decoration plus outgoing text is a
    /// leak channel (remember who was seen, put it in a sent message), so
    /// that pair gets its own warning.
    pub fn warnings(&self) -> Vec<&'static str> {
        let mut warnings: Vec<&'static str> = self
            .declared
            .permissions
            .iter()
            .map(|permission| permission.plain_language())
            .collect();
        if self.declared.permissions.contains(&Permission::TextOutgoing)
            && self.declared.permissions.contains(&Permission::DecorateVoice)
        {
            warnings.push(
                "Together, these let the plugin remember who it saw in voice \
                 and put that into a message you send.",
            );
        }
        warnings
    }

    /// The memory the plugin has in its sandbox, in bytes, while it runs.
    pub fn memory(&self) -> Option<usize> {
        self.guest.as_ref().map(|g| g.memory.data_size(&g.store))
    }
}

/// The bundled Voice Tags entry, off, as a scan of an empty folder finds it.
fn bundled_entry() -> Option<Entry> {
    let declared = parse_manifest(BUNDLED_MANIFEST)?;
    Some(Entry {
        id: declared.id.clone(),
        folder: PathBuf::new(),
        bundled: true,
        declared,
        values: BTreeMap::new(),
        hash: None,
        pending: false,
        failed: false,
        last_error: None,
        used: crate::Used::default(),
        guest: None,
    })
}

impl External {
    pub fn take_failure(&mut self) -> bool {
        std::mem::take(&mut self.notice)
    }

    pub fn reload(&mut self, root: &Path) {
        *self = Self {
            scanned: true,
            ..Self::default()
        };
        // Whether a folder in the plugins folder already claims the
        // bundled plugin's id. The user's own copy wins, so the bundled
        // one is then not listed at all: one entry, never two.
        let mut manual_bundled_id = false;
        if directory(root) {
            if let Ok(files) = fs::read_dir(root) {
                for (i, file) in files.take(65).enumerate() {
                    // Fail closed if an unseen folder might duplicate an id.
                    if i == 64 || file.is_err() {
                        self.entries.clear();
                        break;
                    }
                    let Ok(file) = file else { break };
                    let folder = file.path();
                    if let Some(declared) = manifest(&folder) {
                        manual_bundled_id |= declared.id == BUNDLED_ID;
                        self.entries.push(Entry {
                            id: declared.id.clone(),
                            folder,
                            bundled: false,
                            declared,
                            values: BTreeMap::new(),
                            hash: None,
                            pending: false,
                            failed: false,
                            last_error: None,
                            used: crate::Used::default(),
                            guest: None,
                        });
                    }
                }
            }
        }
        self.entries.sort_by(|a, b| a.id.cmp(&b.id));
        let mut unique = Vec::new();
        for group in self.entries.chunk_by(|a, b| a.id == b.id) {
            if let [e] = group {
                unique.push(e.folder.clone());
            }
        }
        self.entries.retain(|e| unique.contains(&e.folder));
        if !manual_bundled_id {
            if let Some(bundled) = bundled_entry() {
                self.entries.push(bundled);
                self.entries.sort_by(|a, b| a.id.cmp(&b.id));
            }
        }
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn disable(&mut self, index: usize) {
        if let Some(e) = self.entries.get_mut(index) {
            if e.guest.take().is_some() {
                self.active -= 1;
            }
            e.pending = false;
            let id = e.id.clone();
            self.cache.retain(|(plugin, _), _| plugin != &id);
        }
    }

    /// First click computes a fingerprint. Only a second, explicit confirmation
    /// can instantiate, using the exact buffer checked against that fingerprint.
    /// The manifest is re-read and must still declare exactly what the enable
    /// screen showed, permissions and settings included.
    pub fn enable(&mut self, index: usize) {
        let Some(e) = self.entries.get_mut(index) else {
            return;
        };
        if e.enabled() {
            return;
        }
        let confirm = std::mem::take(&mut e.pending);
        e.failed = true;
        // The manifest is re-read and must still declare exactly what the
        // enable screen showed; for the bundled plugin both come from the
        // embedded copy, so nothing on disk can change them.
        let declared_now = if e.bundled {
            parse_manifest(BUNDLED_MANIFEST)
        } else {
            manifest(&e.folder)
        };
        if self.active >= BUDGET / MEMORY {
            e.last_error = Some("too many plugins are already running");
            return;
        }
        if declared_now.as_ref() != Some(&e.declared) {
            e.last_error = Some("its manifest changed since it was listed");
            return;
        }
        let bytes = if e.bundled {
            BUNDLED_WASM.to_vec()
        } else {
            let Some(bytes) = read(&e.folder, "plugin.wasm", MODULE) else {
                e.last_error = Some("its plugin.wasm could not be read");
                return;
            };
            bytes
        };
        let hash = format!("{:x}", Sha256::digest(&bytes));
        let same = e.hash.as_ref() == Some(&hash);
        e.hash = Some(hash);
        if !confirm {
            e.pending = true;
        } else if same {
            let permissions = e.declared.permissions.clone();
            let Ok(Some(guest)) = catch_unwind(|| Guest::new(&bytes, &permissions)) else {
                e.last_error = Some("it could not start");
                return;
            };
            e.guest = Some(Box::new(guest));
            self.active += 1;
            let id = e.id.clone();
            self.cache.retain(|(plugin, _), _| plugin != &id);
        } else {
            e.last_error = Some("it changed since its fingerprint was shown");
            return;
        }
        e.failed = false;
        e.last_error = None;
    }

    /// Change one declared setting. Values that do not fit are refused.
    pub fn set_setting(
        &mut self,
        index: usize,
        key: &str,
        value: crate::SettingValue,
    ) -> bool {
        let Some(entry) = self.entries.get_mut(index) else {
            return false;
        };
        let Some(setting) = entry.declared.settings.iter().find(|s| s.key == key) else {
            return false;
        };
        let Some(value) = setting.accept(&value) else {
            return false;
        };
        entry.values.insert(key.to_string(), value);
        self.cache.clear();
        true
    }

    /// Saved setting values by plugin id, for the config file.
    pub(crate) fn saved_values(
        &self,
    ) -> BTreeMap<String, BTreeMap<String, crate::SettingValue>> {
        self.entries
            .iter()
            .filter(|e| !e.values.is_empty())
            .map(|e| (e.id.clone(), e.values.clone()))
            .collect()
    }

    /// Apply values saved in the config file after a scan. Anything the
    /// manifest no longer declares, or that no longer fits, is dropped.
    pub(crate) fn apply_saved(
        &mut self,
        saved: &BTreeMap<String, BTreeMap<String, crate::SettingValue>>,
    ) {
        for index in 0..self.entries.len() {
            let Some(values) = saved.get(&self.entries[index].id).cloned() else {
                continue;
            };
            for (key, value) in values {
                self.set_setting(index, &key, value);
            }
        }
    }

    /// One guest failed: count it, and disable the plugin at three.
    fn note_failure(&mut self, index: usize, panic: bool, reason: &'static str) {
        let Some(entry) = self.entries.get_mut(index) else {
            return;
        };
        entry.last_error = Some(reason);
        let Some(guest) = &mut entry.guest else {
            return;
        };
        guest.failures = if panic { 3 } else { guest.failures + 1 };
        if guest.failures >= 3 {
            entry.guest = None;
            self.active -= 1;
            entry.failed = true;
            self.notice = true;
            let id = entry.id.clone();
            self.cache.retain(|(plugin, _), _| plugin != &id);
        }
    }

    pub(super) fn filter(&mut self, edit: bool, text: &mut String) {
        if self.active == 0 || text.is_empty() || text.len() > TEXT {
            return;
        }
        for index in 0..self.entries.len() {
            let outcome = {
                let entry = &mut self.entries[index];
                let Some(guest) = &mut entry.guest else {
                    continue;
                };
                let Some(hook) = (if edit { guest.edit } else { guest.send }) else {
                    continue;
                };
                let began = std::time::Instant::now();
                let result = catch_unwind(AssertUnwindSafe(|| guest.call_text(hook, text)));
                entry.used.since(began);
                result
            };
            match outcome {
                Ok(Ok(())) => {}
                Ok(Err(reason)) => self.note_failure(index, false, reason),
                Err(_) => self.note_failure(index, true, "it crashed"),
            }
        }
    }

    /// Ask every enabled decoration plugin about one voice participant.
    /// `None` means no opinion anywhere (no plugin, no answer, or every
    /// answer failed), so the caller draws the core chip and label. Chips
    /// gather across plugins, capped; the first label opinion wins, and an
    /// explicit hidden label beats the core one.
    pub fn decorate_voice_participant(
        &mut self,
        request: &VoiceParticipantRequest,
    ) -> Option<VoiceDecoration> {
        if self.active == 0 {
            return None;
        }
        let mut answer: Option<VoiceDecoration> = None;
        for index in 0..self.entries.len() {
            let (id, json, bundled) = {
                let entry = &self.entries[index];
                if !entry
                    .guest
                    .as_ref()
                    .is_some_and(|guest| guest.decorate_voice.is_some())
                {
                    continue;
                }
                (
                    entry.id.clone(),
                    voice_request_json(request, &entry.values, &entry.declared.settings),
                    entry.bundled,
                )
            };
            if json.len() > TEXT {
                continue;
            }
            let key = (id, json);
            let opinion = match self.cache.get(&key) {
                Some(cached) => cached.clone(),
                None => {
                    let outcome = {
                        let entry = &mut self.entries[index];
                        let guest = entry.guest.as_mut().expect("checked above");
                        let hook = guest.decorate_voice.expect("checked above");
                        let began = std::time::Instant::now();
                        let result = catch_unwind(AssertUnwindSafe(|| {
                            guest.call_json(hook, &key.1).and_then(|text| match text {
                                None => Ok(None),
                                Some(text) => parse_decoration(&text)
                                    .map(Some)
                                    .ok_or("it gave an invalid answer"),
                            })
                        }));
                        entry.used.since(began);
                        result
                    };
                    match outcome {
                        Ok(Ok(opinion)) => {
                            if self.cache.len() >= CACHE {
                                self.cache.clear();
                            }
                            self.cache.insert(key, opinion.clone());
                            opinion
                        }
                        // A trap, fuel exhaustion or a malformed answer:
                        // core behaviour for this participant. A foreign
                        // plugin takes a strike towards disabling; the
                        // bundled one must not die because one participant
                        // or tag is odd, so it degrades per participant,
                        // remembers the failure for this exact request
                        // (no retry every frame), and says why on its
                        // page instead.
                        Ok(Err(reason)) => {
                            if bundled {
                                self.entries[index].last_error = Some(reason);
                                if self.cache.len() >= CACHE {
                                    self.cache.clear();
                                }
                                self.cache.insert(key, None);
                            } else {
                                self.note_failure(index, false, reason);
                            }
                            continue;
                        }
                        Err(_) => {
                            if bundled {
                                self.entries[index].last_error = Some("it crashed");
                                if self.cache.len() >= CACHE {
                                    self.cache.clear();
                                }
                                self.cache.insert(key, None);
                            } else {
                                self.note_failure(index, true, "it crashed");
                            }
                            continue;
                        }
                    }
                }
            };
            // A cached `None` is a remembered "no opinion", not a failure;
            // failures are never cached, so they are counted here instead.
            let Some(opinion) = opinion else {
                continue;
            };
            let gathered = answer.get_or_insert_with(VoiceDecoration::default);
            for chip in opinion.chips {
                if gathered.chips.len() < MAX_TOTAL_CHIPS {
                    gathered.chips.push(chip);
                }
            }
            match (&gathered.label, opinion.label) {
                (LabelDecision::Text(..), _) => {}
                (_, LabelDecision::Text(text, tone)) => {
                    gathered.label = LabelDecision::Text(text, tone);
                }
                (LabelDecision::Core, LabelDecision::Hidden) => {
                    gathered.label = LabelDecision::Hidden;
                }
                _ => {}
            }
        }
        answer
    }
}

type Hook = TypedFunc<i32, i64>;
struct Guest {
    store: Store<StoreLimits>,
    memory: Memory,
    send: Option<Hook>,
    edit: Option<Hook>,
    decorate_voice: Option<Hook>,
    failures: u8,
}

// Store limits apply during instantiation and growth. Check declarations before
// compilation too, including compressed local runs and explicit maxima.
fn preflight(bytes: &[u8]) -> Option<()> {
    use wasmparser::{Parser, Payload::*};
    if bytes.len() > MODULE {
        return None;
    }
    let mut locals = 0u32;
    for payload in Parser::new(0).parse_all(bytes) {
        match payload.ok()? {
            ImportSection(s) if s.count() != 0 => return None,
            StartSection { .. } => return None,
            TypeSection(s) if s.count() > 1024 => return None,
            FunctionSection(s) if s.count() > 2048 => return None,
            GlobalSection(s) if s.count() > 256 => return None,
            ExportSection(s) if s.count() > 64 => return None,
            ElementSection(s) if s.count() > 128 => return None,
            DataSection(s) if s.count() > 128 => return None,
            DataCountSection { count, .. } if count > 128 => return None,
            MemorySection(s) => {
                if s.count() > 1 {
                    return None;
                }
                for memory in s {
                    let m = memory.ok()?;
                    let pages = (MEMORY / 65536) as u64;
                    if m.shared
                        || m.memory64
                        || m.page_size_log2.is_some()
                        || m.initial > pages
                        || m.maximum.is_some_and(|n| n > pages)
                    {
                        return None;
                    }
                }
            }
            TableSection(s) => {
                if s.count() > 1 {
                    return None;
                }
                for table in s {
                    let t = table.ok()?.ty;
                    if t.shared
                        || t.table64
                        || t.initial > 4096
                        || t.maximum.is_some_and(|n| n > 4096)
                    {
                        return None;
                    }
                }
            }
            CodeSectionEntry(body) => {
                if body.range().len() > 65536 {
                    return None;
                }
                for local in body.get_locals_reader().ok()? {
                    locals = locals.checked_add(local.ok()?.0)?;
                    if locals > 16384 {
                        return None;
                    }
                }
            }
            _ => {}
        }
    }
    Some(())
}

impl Guest {
    fn new(bytes: &[u8], permissions: &[Permission]) -> Option<Self> {
        preflight(bytes)?;
        let mut config = Config::default();
        config
            .consume_fuel(true)
            .enforced_limits(EnforcedLimits::strict())
            .set_max_recursion_depth(128);
        let engine = Engine::new(&config);
        let module = Module::new(&engine, bytes).ok()?;
        if module.imports().next().is_some() {
            return None;
        }
        let limits = StoreLimitsBuilder::new()
            .instances(1)
            .memories(1)
            .memory_size(MEMORY)
            .tables(1)
            .table_elements(4096)
            .trap_on_grow_failure(true)
            .build();
        let mut store = Store::new(&engine, limits);
        store.limiter(|l| l);
        store.set_fuel(FUEL).ok()?;
        let instance = Linker::new(&engine)
            .instantiate_and_start(&mut store, &module)
            .ok()?;
        let memory = instance.get_memory(&store, "memory")?;
        // A hook is only wired up when the manifest declared its permission,
        // whatever else the module exports.
        let text = permissions.contains(&Permission::TextOutgoing);
        let send = text
            .then(|| instance.get_typed_func(&store, "before_send").ok())
            .flatten();
        let edit = text
            .then(|| instance.get_typed_func(&store, "before_edit").ok())
            .flatten();
        let decorate_voice = permissions
            .contains(&Permission::DecorateVoice)
            .then(|| {
                instance
                    .get_typed_func(&store, "decorate_voice_participant")
                    .ok()
            })
            .flatten();
        if send.is_none() && edit.is_none() && decorate_voice.is_none() {
            return None;
        }
        Some(Self {
            store,
            memory,
            send,
            edit,
            decorate_voice,
            failures: 0,
        })
    }

    /// Write `input` at offset 0 and run `hook`. `Err` is a failure
    /// (trap, fuel, bad result) with its plain-words reason; `Ok(None)`
    /// is the guest's "no opinion"; `Ok(Some(text))` is its answer.
    fn call(&mut self, hook: Hook, input: &[u8]) -> Result<Option<String>, &'static str> {
        if input.len() > TEXT {
            return Err("the request was too large");
        }
        self.store
            .set_fuel(FUEL)
            .map_err(|_| "it could not start")?;
        self.memory
            .write(&mut self.store, 0, input)
            .map_err(|_| "it ran out of memory")?;
        let packed = hook
            .call(&mut self.store, input.len() as i32)
            .map_err(|e| {
                if e.to_string().contains("fuel") {
                    "it ran out of fuel"
                } else {
                    "it trapped"
                }
            })? as u64;
        if packed == 0 {
            return Ok(None);
        }
        let start = (packed >> 32) as usize;
        let len = packed as u32 as usize;
        if len == 0 || len > TEXT {
            return Err("it gave an invalid answer");
        }
        let bytes = self
            .memory
            .data(&self.store)
            .get(start..start.checked_add(len).ok_or("it gave an invalid answer")?)
            .ok_or("it gave an invalid answer")?;
        Ok(Some(
            std::str::from_utf8(bytes)
                .map_err(|_| "it gave an invalid answer")?
                .to_string(),
        ))
    }

    fn call_text(&mut self, hook: Hook, text: &mut String) -> Result<(), &'static str> {
        let Some(value) = self.call(hook, text.as_bytes())? else {
            return Ok(());
        };
        if value.trim().is_empty() || value.encode_utf16().count() > 2000 {
            return Err("it gave an invalid answer");
        }
        *text = value;
        Ok(())
    }

    fn call_json(
        &mut self,
        hook: Hook,
        request: &str,
    ) -> Result<Option<String>, &'static str> {
        self.call(hook, request.as_bytes())
    }
}
