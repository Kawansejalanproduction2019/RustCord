use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Tree(PathBuf);
impl Tree {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "rencord-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        Self(root)
    }
    fn add(&self, id: &str, bytes: &[u8]) -> PathBuf {
        let dir = self.0.join(id);
        fs::create_dir(&dir).unwrap();
        fs::write(
            dir.join("manifest.json"),
            format!(r#"{{"api_version":1,"id":"{id}"}}"#),
        )
        .unwrap();
        fs::write(dir.join("plugin.wasm"), bytes).unwrap();
        dir
    }
    fn add_manifest(&self, folder: &str, manifest: &str, bytes: &[u8]) -> PathBuf {
        let dir = self.0.join(folder);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("manifest.json"), manifest).unwrap();
        fs::write(dir.join("plugin.wasm"), bytes).unwrap();
        dir
    }
    fn scan(&self) -> External {
        let mut host = External::default();
        host.reload(&self.0);
        host
    }
}
impl Drop for Tree {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn module(body: &str) -> Vec<u8> {
    wat::parse_str(format!(
        r#"(module (memory (export "memory") 1)
        (func (export "before_send") (param i32) (result i64) {body}))"#
    ))
    .unwrap()
}

fn start(host: &mut External, index: usize) {
    host.enable(index);
    host.enable(index);
}

#[test]
fn discovery_and_confirmation_are_separate() {
    let tree = Tree::new();
    let path = tree
        .add("example", &module("i64.const 0"))
        .join("plugin.wasm");
    fs::remove_file(&path).unwrap();
    let mut host = tree.scan();
    // The folder plugin, plus the bundled Voice Tags.
    assert_eq!(host.entries.len(), 2);
    assert_eq!(host.entries[0].id, "example");
    assert!(host.entries[0].hash.is_none());
    fs::write(&path, module("i64.const 0")).unwrap();
    host.enable(0);
    assert!(host.entries[0].pending && !host.entries[0].enabled());
    fs::write(&path, module("unreachable")).unwrap();
    host.enable(0);
    assert!(host.entries[0].failed && !host.entries[0].enabled());
    start(&mut host, 0);
    assert!(host.entries[0].enabled());
    host.reload(&tree.0);
    assert!(!host.entries[0].enabled());
    assert_eq!(host.active, 0);
}

#[test]
fn duplicate_ids_and_oversized_files_fail_closed() {
    let tree = Tree::new();
    let a = tree.add("one", &[]);
    let b = tree.add("two", &[]);
    fs::copy(a.join("manifest.json"), b.join("manifest.json")).unwrap();
    // Both copies of the duplicated id are dropped; only the bundled
    // plugin, which no folder claimed, is still listed.
    let scanned = tree.scan();
    assert_eq!(scanned.entries.len(), 1);
    assert!(scanned.entries[0].bundled());
    fs::File::create(b.join("manifest.json"))
        .unwrap()
        .set_len(MANIFEST as u64 + 1)
        .unwrap();
    fs::File::create(a.join("plugin.wasm"))
        .unwrap()
        .set_len(MODULE as u64 + 1)
        .unwrap();
    let mut host = tree.scan();
    assert_eq!(host.entries.len(), 2);
    assert_eq!(host.entries[0].id, "one");
    host.enable(0);
    assert!(host.entries[0].failed && host.entries[0].hash.is_none());
    assert!(Guest::new(&vec![0; MODULE + 1], &[Permission::TextOutgoing]).is_none());
}

#[test]
fn links_are_skipped() {
    let tree = Tree::new();
    let dir = tree.add("test", &[]);
    let link = dir.join("link");
    #[cfg(unix)]
    std::os::unix::fs::symlink(dir.join("plugin.wasm"), &link).unwrap();
    #[cfg(windows)]
    if let Err(err) = std::os::windows::fs::symlink_file(dir.join("plugin.wasm"), &link) {
        if err.raw_os_error() == Some(1314) {
            return;
        }
        panic!("{err}");
    }
    assert!(read(&dir, "link", MODULE).is_none());
}

#[test]
fn preflight_refuses_imports_starts_and_large_declarations() {
    for declaration in [
        r#"(import "host" "quest" (func))"#,
        r#"(import "wasi_snapshot_preview1" "fd_read" (func))"#,
        "(func $init unreachable) (start $init)",
        "(memory 257)",
        "(memory 1 257)",
        "(memory 1) (memory 1)",
        "(table 4097 funcref)",
        "(table 1 4097 funcref)",
    ] {
        let bytes = wat::parse_str(format!("(module {declaration})")).unwrap();
        assert!(preflight(&bytes).is_none(), "{declaration}");
    }
}

#[test]
fn malformed_results_and_traps_disable_without_changing_text() {
    for body in [
        "unreachable",
        "(loop br 0) unreachable",
        "i32.const 256 memory.grow drop i64.const 0",
        "i64.const -1",
        "i64.const 16385",
        "i64.const 281474976710657",
        "i32.const 0 i32.const 255 i32.store8 i64.const 1",
    ] {
        let tree = Tree::new();
        tree.add("bad", &module(body));
        let mut host = tree.scan();
        start(&mut host, 0);
        let mut text = "original".to_owned();
        for i in 1..=3 {
            host.filter(false, &mut text);
            assert_eq!(text, "original");
            assert_eq!(host.entries[0].enabled(), i < 3, "{body}");
        }
        assert!(host.entries[0].failed);
        assert!(host.entries[0].last_error().is_some(), "{body}");
        assert!(host.take_failure());
        assert!(!host.take_failure());
        assert_eq!(host.active, 0);
    }
}

#[test]
fn account_change_discards_guest_and_pending_confirmation() {
    use discord::model::Id;
    let tree = Tree::new();
    let bytes = wat::parse_str(
        r#"(module (memory (export "memory") 1)
        (func (export "before_edit") (param i32) (result i64) i64.const 1))"#,
    )
    .unwrap();
    tree.add("running", &bytes);
    tree.add("waiting", &bytes);
    let mut host = crate::Rencord::load(None);
    host.set_me(Some(Id(1)));
    host.external.reload(&tree.0);
    start(&mut host.external, 0);
    host.external.enable(1);
    let mut text = "sample".to_owned();
    assert!(host.before_edit(Id(5), &mut text));
    assert_eq!(text, "s");
    host.set_me(Some(Id(2)));
    assert!(host.external.entries().is_empty());
    assert_eq!(host.external.active, 0);
    let mut text = "sample".to_owned();
    assert!(host.before_edit(Id(5), &mut text));
    assert_eq!(text, "sample");
}

#[test]
fn aggregate_reservation_and_missing_hook() {
    let tree = Tree::new();
    let bytes = module("i32.const 0 i32.const 65 i32.store8 i64.const 1");
    for i in 0..5 {
        tree.add(&format!("p{i}"), &bytes);
    }
    let mut host = tree.scan();
    for i in 0..5 {
        start(&mut host, i);
    }
    assert_eq!(host.active, 4);
    assert!(!host.entries[4].enabled());
    host.disable(0);
    start(&mut host, 4);
    assert!(host.entries[4].enabled());
    let mut text = "hello".to_owned();
    host.filter(true, &mut text);
    assert_eq!(text, "hello");
    host.filter(false, &mut text);
    assert_eq!(text, "A");
}

const VOICE_TAGS_MANIFEST: &str = r#"{"api_version":2,"id":"voice-tags","name":"Voice Tags",
    "description":"Server tag and elapsed time in the voice list.",
    "permissions":["decorate.voice"],
    "settings":[{"key":"show_elapsed","kind":"bool","label":"Show elapsed time","default":true},
                {"key":"show_tag","kind":"bool","label":"Show server tag","default":true}]}"#;

/// A guest whose `decorate_voice_participant` always answers `answer`.
fn decorate_guest(answer: &str) -> Vec<u8> {
    let escaped = answer.replace('\\', "\\\\").replace('"', "\\\"");
    let packed = (16384u64 << 32) | answer.len() as u64;
    wat::parse_str(format!(
        r#"(module (memory (export "memory") 1)
        (data (i32.const 16384) "{escaped}")
        (func (export "decorate_voice_participant") (param i32) (result i64)
            i64.const {packed}))"#
    ))
    .unwrap()
}

fn request(elapsed_secs: u64) -> VoiceParticipantRequest {
    VoiceParticipantRequest {
        channel_id: "111".into(),
        guild_id: Some("222".into()),
        user_id: "333".into(),
        username: "someone".into(),
        global_name: Some("Some One".into()),
        bot: false,
        server_tag: Some(ServerTagInfo {
            tag: "RSWN".into(),
            badge: Some("https://cdn.example/badge.png".into()),
            guild_id: Some("222".into()),
        }),
        muted: false,
        deafened: false,
        streaming: false,
        video: false,
        elapsed_secs: Some(elapsed_secs),
        is_me: false,
    }
}

#[test]
fn manifest_v2_is_parsed_and_v1_is_unchanged() {
    let v2 = parse_manifest(VOICE_TAGS_MANIFEST.as_bytes()).unwrap();
    assert_eq!(v2.name, "Voice Tags");
    assert_eq!(v2.permissions, [Permission::DecorateVoice]);
    assert_eq!(v2.settings.len(), 2);
    assert_eq!(
        v2.settings[0].default_value(),
        crate::SettingValue::Bool(true)
    );
    let v1 = parse_manifest(br#"{"api_version":1,"id":"example"}"#).unwrap();
    assert_eq!(v1.name, "example");
    assert_eq!(v1.permissions, [Permission::TextOutgoing]);
    assert!(v1.settings.is_empty());
}

#[test]
fn manifests_outside_the_closed_set_are_rejected() {
    for manifest in [
        // Version 1 with any new field.
        r#"{"api_version":1,"id":"a","name":"A"}"#,
        r#"{"api_version":1,"id":"a","permissions":["text.outgoing"]}"#,
        // Unknown version, unknown field.
        r#"{"api_version":3,"id":"a","name":"A","permissions":["decorate.voice"]}"#,
        r#"{"api_version":2,"id":"a","name":"A","permissions":["decorate.voice"],"extra":1}"#,
        // Missing name or permissions, empty or repeated permissions.
        r#"{"api_version":2,"id":"a","permissions":["decorate.voice"]}"#,
        r#"{"api_version":2,"id":"a","name":"A"}"#,
        r#"{"api_version":2,"id":"a","name":"A","permissions":[]}"#,
        r#"{"api_version":2,"id":"a","name":"A","permissions":["decorate.voice","decorate.voice"]}"#,
        // Permissions with no hook in this build are not accepted either:
        // the enable screen must never promise less than the plugin may do.
        r#"{"api_version":2,"id":"a","name":"A","permissions":["messages.content"]}"#,
        r#"{"api_version":2,"id":"a","name":"A","permissions":["decorate.user"]}"#,
        r#"{"api_version":2,"id":"a","name":"A","permissions":["everything"]}"#,
        // Bad settings: repeated key, unknown kind, default outside range,
        // select default not an option, fields that do not fit the kind.
        r#"{"api_version":2,"id":"a","name":"A","permissions":["decorate.voice"],"settings":[{"key":"x","kind":"bool","label":"X"},{"key":"x","kind":"bool","label":"Y"}]}"#,
        r#"{"api_version":2,"id":"a","name":"A","permissions":["decorate.voice"],"settings":[{"key":"x","kind":"colour","label":"X"}]}"#,
        r#"{"api_version":2,"id":"a","name":"A","permissions":["decorate.voice"],"settings":[{"key":"x","kind":"number","label":"X","min":0,"max":10,"default":11}]}"#,
        r#"{"api_version":2,"id":"a","name":"A","permissions":["decorate.voice"],"settings":[{"key":"x","kind":"select","label":"X","default":"z","options":[{"value":"a","label":"A"}]}]}"#,
        r#"{"api_version":2,"id":"a","name":"A","permissions":["decorate.voice"],"settings":[{"key":"x","kind":"bool","label":"X","min":0}]}"#,
    ] {
        assert!(parse_manifest(manifest.as_bytes()).is_none(), "{manifest}");
    }
}

#[test]
fn decorate_answers_and_settings_travel_in_the_request() {
    let tree = Tree::new();
    tree.add_manifest(
        "voice-tags",
        VOICE_TAGS_MANIFEST,
        &decorate_guest(
            r#"{"chips":[{"text":"RSWN","badge":"https://cdn.example/badge.png","tone":"neutral","tooltip":"Server tag"}],"label":"12:34","label_tone":"muted"}"#,
        ),
    );
    let mut host = tree.scan();
    assert_eq!(host.entries[0].name(), "Voice Tags");
    start(&mut host, 0);
    let answer = host.decorate_voice_participant(&request(754)).unwrap();
    assert_eq!(answer.chips.len(), 1);
    assert_eq!(answer.chips[0].text, "RSWN");
    assert_eq!(
        answer.label,
        LabelDecision::Text("12:34".into(), Tone::Neutral)
    );
    // Current setting values are in the request, defaults filled in.
    let json = voice_request_json(
        &request(754),
        &host.entries[0].values,
        &host.entries[0].declared.settings,
    );
    assert!(json.contains(r#""show_elapsed":true"#), "{json}");
    assert!(json.contains(r#""elapsed_secs":754"#), "{json}");
    // An unobserved join travels as null, never as a made-up count.
    let mut unknown = request(754);
    unknown.elapsed_secs = None;
    let json = voice_request_json(&unknown, &host.entries[0].values, &host.entries[0].declared.settings);
    assert!(json.contains(r#""elapsed_secs":null"#), "{json}");
    assert!(json.contains(r#""tag":"RSWN""#), "{json}");
    // A changed setting is validated, then travels instead of the default.
    assert!(host.set_setting(0, "show_elapsed", crate::SettingValue::Bool(false)));
    assert!(!host.set_setting(0, "show_elapsed", crate::SettingValue::Text("no".into())));
    assert!(!host.set_setting(0, "undeclared", crate::SettingValue::Bool(true)));
    let json = voice_request_json(
        &request(754),
        &host.entries[0].values,
        &host.entries[0].declared.settings,
    );
    assert!(json.contains(r#""show_elapsed":false"#), "{json}");
}

#[test]
fn a_hook_without_its_permission_is_never_called() {
    // Declares only decorate.voice, but also exports before_send.
    let tree = Tree::new();
    let bytes = wat::parse_str(
        r#"(module (memory (export "memory") 1)
        (data (i32.const 16384) "{\"chips\":[],\"label\":null}")
        (func (export "before_send") (param i32) (result i64)
            (i32.store8 (i32.const 0) (i32.const 88)) i64.const 1)
        (func (export "decorate_voice_participant") (param i32) (result i64)
            i64.const 70368744177689))"#,
    )
    .unwrap();
    tree.add_manifest("voice-tags", VOICE_TAGS_MANIFEST, &bytes);
    let mut host = tree.scan();
    start(&mut host, 0);
    let mut text = "hello".to_owned();
    host.filter(false, &mut text);
    assert_eq!(text, "hello", "before_send ran without text.outgoing");
    let answer = host.decorate_voice_participant(&request(5)).unwrap();
    assert_eq!(answer.label, LabelDecision::Hidden);

    // The mirror image: a text plugin exporting the decoration hook.
    let tree = Tree::new();
    tree.add_manifest(
        "texty",
        r#"{"api_version":2,"id":"texty","name":"Texty","permissions":["text.outgoing"]}"#,
        &bytes,
    );
    let mut host = tree.scan();
    start(&mut host, 0);
    assert!(host.decorate_voice_participant(&request(5)).is_none());
    let mut text = "hello".to_owned();
    host.filter(false, &mut text);
    assert_eq!(text, "X");
}

#[test]
fn decorate_no_opinion_is_not_a_failure() {
    let tree = Tree::new();
    let bytes = wat::parse_str(
        r#"(module (memory (export "memory") 1)
        (func (export "decorate_voice_participant") (param i32) (result i64) i64.const 0))"#,
    )
    .unwrap();
    tree.add_manifest("voice-tags", VOICE_TAGS_MANIFEST, &bytes);
    let mut host = tree.scan();
    start(&mut host, 0);
    for _ in 0..5 {
        assert!(host.decorate_voice_participant(&request(5)).is_none());
    }
    assert!(host.entries[0].enabled());
    assert!(!host.entries[0].failed);
}

#[test]
fn decorate_failures_fall_back_and_disable_at_three() {
    for answer in [
        "not json",
        r#"{"chips":[{"text":"waytoolongchiptext"}]}"#,
        r#"{"chips":[{"text":"A"},{"text":"B"},{"text":"C"}]}"#,
        r#"{"chips":[{"text":"A","badge":"http://example.com/b.png"}]}"#,
        r#"{"label":"12:34","label_tone":"loud"}"#,
    ] {
        let tree = Tree::new();
        tree.add_manifest("voice-tags", VOICE_TAGS_MANIFEST, &decorate_guest(answer));
        let mut host = tree.scan();
        start(&mut host, 0);
        for i in 1..=3 {
            assert!(
                host.decorate_voice_participant(&request(5)).is_none(),
                "{answer}"
            );
            assert_eq!(host.entries[0].enabled(), i < 3, "{answer}");
        }
        assert!(host.entries[0].failed);
        assert!(host.entries[0].last_error().is_some(), "{answer}");
        assert!(host.take_failure());
        assert_eq!(host.active, 0);
    }
    // Traps and fuel exhaustion behave the same.
    for body in ["unreachable", "(loop br 0) unreachable"] {
        let tree = Tree::new();
        let bytes = wat::parse_str(format!(
            r#"(module (memory (export "memory") 1)
            (func (export "decorate_voice_participant") (param i32) (result i64) {body}))"#
        ))
        .unwrap();
        tree.add_manifest("voice-tags", VOICE_TAGS_MANIFEST, &bytes);
        let mut host = tree.scan();
        start(&mut host, 0);
        for i in 1..=3 {
            assert!(host.decorate_voice_participant(&request(5)).is_none());
            assert_eq!(host.entries[0].enabled(), i < 3, "{body}");
        }
        assert!(host.entries[0].failed);
    }
}

#[test]
fn decorate_answers_are_cached_by_exact_request() {
    // Answers once, then traps: a repeat of the same request must come
    // from the cache, and a changed elapsed second must ask again.
    let answer = r#"{"chips":[],"label":"0:05"}"#;
    let escaped = answer.replace('"', "\\\"");
    let packed = (16384u64 << 32) | answer.len() as u64;
    let bytes = wat::parse_str(format!(
        r#"(module (memory (export "memory") 1)
        (global $calls (mut i32) (i32.const 0))
        (data (i32.const 16384) "{escaped}")
        (func (export "decorate_voice_participant") (param i32) (result i64)
            (if (i32.gt_u (global.get $calls) (i32.const 0)) (then unreachable))
            (global.set $calls (i32.const 1))
            i64.const {packed}))"#
    ))
    .unwrap();
    let tree = Tree::new();
    tree.add_manifest("voice-tags", VOICE_TAGS_MANIFEST, &bytes);
    let mut host = tree.scan();
    start(&mut host, 0);
    let first = host.decorate_voice_participant(&request(5)).unwrap();
    assert_eq!(host.decorate_voice_participant(&request(5)), Some(first));
    assert!(host.entries[0].enabled(), "the cache spared the guest");
    assert!(host.decorate_voice_participant(&request(6)).is_none());
    assert!(host.entries[0].enabled(), "one strike, not three");
    // Changing a setting clears the cache, so the guest is asked again.
    assert!(host.set_setting(0, "show_elapsed", crate::SettingValue::Bool(false)));
    assert!(host.decorate_voice_participant(&request(5)).is_none());
}

#[test]
fn label_decisions_and_unknown_fields() {
    let hidden = parse_decoration(r#"{"chips":[],"label":null,"future":true}"#).unwrap();
    assert_eq!(hidden.label, LabelDecision::Hidden);
    let core = parse_decoration(r#"{"chips":[]}"#).unwrap();
    assert_eq!(core.label, LabelDecision::Core);
    let text = parse_decoration(r#"{"label":"1:02:03","label_tone":"accent"}"#).unwrap();
    assert_eq!(
        text.label,
        LabelDecision::Text("1:02:03".into(), Tone::Accent)
    );
    assert!(parse_decoration(r#"{"label":""}"#).is_none());
    assert!(parse_decoration(r#"[]"#).is_none());
    assert!(parse_decoration(r#"{"chips":{}}"#).is_none());
}

#[test]
fn warnings_name_each_permission_and_the_leak_pair() {
    let tree = Tree::new();
    tree.add_manifest(
        "both",
        r#"{"api_version":2,"id":"both","name":"Both","permissions":["decorate.voice","text.outgoing"]}"#,
        &[],
    );
    tree.add("plain", &[]);
    let host = tree.scan();
    let both = host.entries.iter().find(|e| e.id == "both").unwrap();
    assert_eq!(both.warnings().len(), 3);
    assert!(both.warnings()[2].contains("remember who it saw"));
    let plain = host.entries.iter().find(|e| e.id == "plain").unwrap();
    assert_eq!(plain.warnings().len(), 1);
    assert!(plain.warnings()[0].contains("private messages"));
}

#[test]
fn a_manifest_changed_after_the_fingerprint_is_not_confirmed() {
    let tree = Tree::new();
    let dir = tree.add_manifest(
        "voice-tags",
        VOICE_TAGS_MANIFEST,
        &decorate_guest(r#"{"chips":[],"label":null}"#),
    );
    let mut host = tree.scan();
    host.enable(0);
    assert!(host.entries[0].pending);
    // Same module, wider permissions than the screen showed.
    fs::write(
        dir.join("manifest.json"),
        r#"{"api_version":2,"id":"voice-tags","name":"Voice Tags","permissions":["decorate.voice","text.outgoing"]}"#,
    )
    .unwrap();
    host.enable(0);
    assert!(!host.entries[0].enabled());
    assert!(host.entries[0].failed);
}

#[test]
fn external_settings_survive_a_restart_but_the_plugin_stays_off() {
    let tree = Tree::new();
    tree.add_manifest(
        "voice-tags",
        VOICE_TAGS_MANIFEST,
        &decorate_guest(r#"{"chips":[],"label":null}"#),
    );
    let config = tree.0.join("rencord.json");
    let mut host = crate::Rencord::load(Some(config.clone()));
    host.reload_external(&tree.0);
    start(&mut host.external, 0);
    host.set_external_setting(0, "show_elapsed", crate::SettingValue::Bool(false));

    let mut host = crate::Rencord::load(Some(config));
    host.reload_external(&tree.0);
    let entry = &host.external.entries()[0];
    assert!(!entry.enabled(), "external plugins never restart enabled");
    assert_eq!(
        entry.setting_value(&entry.settings()[0]),
        crate::SettingValue::Bool(false)
    );
}

/// The built voice-tags plugin, end to end. Run with
/// `VOICE_TAGS_WASM=examples/plugins/voice-tags/plugin.wasm cargo test -p
/// rencord -- --ignored voice_tags`.
#[test]
#[ignore = "needs the built voice-tags plugin.wasm"]
fn voice_tags_built_plugin_reproduces_the_core_chip_and_label() {
    let path = std::env::var("VOICE_TAGS_WASM").expect("VOICE_TAGS_WASM is set");
    let bytes = fs::read(path).unwrap();
    let tree = Tree::new();
    tree.add_manifest("voice-tags", VOICE_TAGS_MANIFEST, &bytes);
    let mut host = tree.scan();
    start(&mut host, 0);
    let answer = host.decorate_voice_participant(&request(754)).unwrap();
    assert_eq!(answer.chips.len(), 1);
    assert_eq!(answer.chips[0].text, "RSWN");
    assert_eq!(
        answer.chips[0].badge.as_deref(),
        Some("https://cdn.example/badge.png")
    );
    assert_eq!(
        answer.label,
        LabelDecision::Text("12:34".into(), Tone::Neutral)
    );
    // Its settings reach it: no elapsed label, and no chip.
    assert!(host.set_setting(0, "show_elapsed", crate::SettingValue::Bool(false)));
    let answer = host.decorate_voice_participant(&request(754)).unwrap();
    assert_eq!(answer.label, LabelDecision::Hidden);
    assert_eq!(answer.chips.len(), 1);
    assert!(host.set_setting(0, "show_tag", crate::SettingValue::Bool(false)));
    let answer = host.decorate_voice_participant(&request(754)).unwrap();
    assert!(answer.chips.is_empty());
    // No observed join: the host sends null and the plugin hides the
    // timer instead of counting from when RustCord opened, while the
    // chip still shows.
    assert!(host.set_setting(0, "show_tag", crate::SettingValue::Bool(true)));
    let mut unknown = request(754);
    unknown.elapsed_secs = None;
    let answer = host.decorate_voice_participant(&unknown).unwrap();
    assert_eq!(answer.label, LabelDecision::Hidden);
    assert_eq!(answer.chips.len(), 1);
    // An hour or more formats like the core label.
    assert!(host.set_setting(0, "show_elapsed", crate::SettingValue::Bool(true)));
    let answer = host.decorate_voice_participant(&request(3723)).unwrap();
    assert_eq!(
        answer.label,
        LabelDecision::Text("1:02:03".into(), Tone::Neutral)
    );
}

#[test]
fn bundled_voice_tags_is_listed_off_and_runs_when_enabled() {
    // No plugins folder at all, then an empty one: Voice Tags is there
    // either way, off, with its manifest's name, permissions and settings.
    let empty = Tree::new();
    for root in [PathBuf::from("/nonexistent/rencord-plugins"), empty.0.clone()] {
        let mut host = External::default();
        host.reload(&root);
        assert_eq!(host.entries.len(), 1, "{root:?}");
        let entry = &host.entries[0];
        assert_eq!(entry.id, BUNDLED_ID);
        assert!(entry.bundled());
        assert!(!entry.enabled(), "bundled does not mean on");
        assert_eq!(entry.name(), "Voice Tags");
        assert_eq!(entry.permissions(), [Permission::DecorateVoice]);
        assert_eq!(entry.settings().len(), 2);
        // The embedded module is the tested voice-tags build, byte for
        // byte, and the enable screen fingerprints exactly that.
        host.enable(0);
        assert!(host.entries[0].pending && !host.entries[0].enabled());
        assert_eq!(
            host.entries[0].hash.as_deref(),
            Some("04dffa13d252cfc48911b77698e33cbd600cbd21d6c61992eef3b48dc4c1aeed")
        );
        host.enable(0);
        assert!(host.entries[0].enabled());
        // It really decorates: the worn tag as a chip, the elapsed label,
        // and no timer where the join is unknown.
        let answer = host.decorate_voice_participant(&request(754)).unwrap();
        assert_eq!(answer.chips.len(), 1);
        assert_eq!(answer.chips[0].text, "RSWN");
        assert_eq!(
            answer.label,
            LabelDecision::Text("12:34".into(), Tone::Neutral)
        );
        let mut unknown = request(754);
        unknown.elapsed_secs = None;
        let answer = host.decorate_voice_participant(&unknown).unwrap();
        assert_eq!(answer.label, LabelDecision::Hidden);
        assert_eq!(answer.chips.len(), 1);
        // A reload turns it off again, like every external plugin.
        host.reload(&root);
        assert_eq!(host.entries.len(), 1);
        assert!(!host.entries[0].enabled());
        assert_eq!(host.active, 0);
    }
}

#[test]
fn a_manual_voice_tags_copy_wins_over_the_bundled_one() {
    // The user already copied voice-tags into the folder themselves (the
    // old zip): one entry, theirs, and their files are left alone.
    let tree = Tree::new();
    let dir = tree.add_manifest(
        "voice-tags",
        VOICE_TAGS_MANIFEST,
        &decorate_guest(r#"{"chips":[],"label":null}"#),
    );
    let before = fs::read(dir.join("plugin.wasm")).unwrap();
    let mut host = tree.scan();
    assert_eq!(host.entries.len(), 1, "never listed twice");
    assert!(!host.entries[0].bundled());
    start(&mut host, 0);
    let answer = host.decorate_voice_participant(&request(754)).unwrap();
    assert_eq!(answer.label, LabelDecision::Hidden, "the manual copy ran");
    assert!(answer.chips.is_empty());
    assert_eq!(fs::read(dir.join("plugin.wasm")).unwrap(), before);
    // Removing their copy brings the bundled one back on the next scan.
    fs::remove_dir_all(&dir).unwrap();
    host.reload(&tree.0);
    assert_eq!(host.entries.len(), 1);
    assert!(host.entries[0].bundled());
    assert!(!host.entries[0].enabled());
}


#[test]
fn bundled_voice_tags_survives_a_realistic_voice_list() {
    // Regression: in a real voice list the bundled plugin disabled
    // itself after an error. Its request there is ~500 bytes (19-digit
    // snowflakes, a real badge URL), and at the old 100,000 fuel budget
    // the guest ran out mid-answer; the synthetic request above is
    // 355 bytes and barely fit. Every participant here must get an
    // answer and the plugin must stay enabled.
    let mut host = External::default();
    host.reload(&PathBuf::from("/nonexistent/rencord-plugins"));
    start(&mut host, 0);
    assert!(host.entries[0].enabled());
    let badge = "https://cdn.discordapp.com/guild-tag-badges/1234567890123456789/abcdef0123456789abcdef0123456789.png?size=32";
    let people = [
        ("sabella", "sabella", Some(("ZORA", badge)), Some(50 * 3600 + 24 * 60 + 10)),
        ("alunaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "Aluna \u{2728}\u{1f319} the very long global name here ok", Some(("\u{2728} MOON", badge)), Some(479 * 3600 + 52 * 60 + 35)),
        ("haru", "haru", Some(("ZORA", badge)), Some(7 * 3600 + 40 * 60 + 6)),
        ("tiaraaaa", "Tiaraaaa \u{1f496}\u{1f496}\u{1f496}", None, None),
        ("aalisya", "aalisya", Some(("\u{3042}\u{3044}\u{3046}\u{3048}\u{304a}\u{304b}\u{304d}\u{304f}\u{3051}\u{3053}\u{3055}\u{3057}", badge)), Some(14 * 60 + 38)),
    ];
    for (i, (username, global, tag, elapsed)) in people.iter().enumerate() {
        let req = VoiceParticipantRequest {
            channel_id: "1234567890123456789".into(),
            guild_id: Some("9876543210987654321".into()),
            user_id: format!("100000000000000000{i}"),
            username: username.to_string(),
            global_name: Some(global.to_string()),
            bot: false,
            server_tag: tag.map(|(t, b)| ServerTagInfo {
                tag: t.into(),
                badge: Some(b.into()),
                guild_id: Some("1234567890123456789".into()),
            }),
            muted: i % 2 == 0,
            deafened: false,
            streaming: i == 1,
            video: i == 2,
            elapsed_secs: *elapsed,
            is_me: i == 0,
        };
        let answer = host
            .decorate_voice_participant(&req)
            .unwrap_or_else(|| panic!("{username} got no answer"));
        assert_eq!(answer.chips.len(), usize::from(tag.is_some()), "{username}");
        match elapsed {
            Some(_) => assert!(matches!(answer.label, LabelDecision::Text(..)), "{username}"),
            None => assert_eq!(answer.label, LabelDecision::Hidden, "{username}"),
        }
        assert!(host.entries[0].enabled(), "disabled after {username}");
        assert_eq!(host.entries[0].last_error(), None, "{username}");
    }
    // The 50-hour label, exactly as the core would draw it.
    let mut req = request(50 * 3600 + 24 * 60 + 10);
    req.channel_id = "1234567890123456789".into();
    req.user_id = "1000000000000000009".into();
    let answer = host.decorate_voice_participant(&req).unwrap();
    assert_eq!(
        answer.label,
        LabelDecision::Text("50:24:10".into(), Tone::Neutral)
    );
}

#[test]
fn bundled_failure_degrades_per_participant_without_disabling() {
    // One odd participant (a tag carrying a control character, which
    // the host refuses in a chip) must not kill the bundled plugin:
    // that participant falls back to the core chip, the reason is
    // recorded, and everyone else still gets decorated.
    let mut host = External::default();
    host.reload(&PathBuf::from("/nonexistent/rencord-plugins"));
    start(&mut host, 0);
    let mut odd = request(60);
    odd.server_tag = Some(ServerTagInfo {
        tag: "A\u{1}B".into(),
        badge: None,
        guild_id: Some("222".into()),
    });
    for _ in 0..5 {
        assert!(host.decorate_voice_participant(&odd).is_none());
        assert!(host.entries[0].enabled(), "bundled plugin stays on");
        assert!(!host.entries[0].failed);
    }
    assert_eq!(
        host.entries[0].last_error(),
        Some("it gave an invalid answer")
    );
    assert!(!host.take_failure(), "no disable notice for a degrade");
    let answer = host.decorate_voice_participant(&request(754)).unwrap();
    assert_eq!(answer.chips[0].text, "RSWN");
    assert!(host.entries[0].enabled());
}
