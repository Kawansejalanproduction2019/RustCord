// RustCord's own (MIT OR Apache-2.0). See crates/voice/NOTICE.md.
//! Discord's "Attenuation": other applications play quieter while someone in the call
//! talks (issue #637). This is not "Stream Attenuation" (`stream_mix`), which lowers a
//! watched Go Live inside RustCord's own mix; this lowers the other applications
//! themselves, through their Windows audio-session volumes.
//!
//! Safety rules, in order:
//! * A session's original volume is recorded before it is first touched, and only that
//!   recorded value is ever restored.
//! * RustCord's own sessions and the shared system-sounds session are never touched.
//! * If the user changes a ducked session's volume themselves, that session is left
//!   alone for the rest of the ducking episode instead of being stomped or restored
//!   over their change.
//! * Turning attenuation off, ending the call (`stop`) and dropping the ducker all
//!   restore immediately. A failed restore keeps its ledger entry so a later `stop`
//!   or drop retries it; nothing is forgotten while it is still lowered.
//!
//! The module is not wired into the call loop yet: that needs a settings field
//! (`settings.rs`, app preferences) and one tick call where the transport already
//! computes who is talking. Until then nothing here runs in the shipped app, so no
//! volume is changed. Declared from `stream_mix` (which reuses [`Ramp`]) until
//! `lib.rs` declares it directly.
use std::collections::{HashMap, HashSet};

/// How far the lowered amount moves toward its target each 20 ms tick: down within
/// about 60 ms when someone starts talking, back up over about half a second.
pub(crate) const ATTACK: f32 = 0.5;
pub(crate) const RELEASE: f32 = 0.1;

/// The ramped "how much is lowered right now" (`0.0..=1.0`), shared by stream
/// attenuation and application ducking so both feel the same.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Ramp {
    lowered: f32,
}

impl Ramp {
    pub(crate) fn lowered(self) -> f32 {
        self.lowered
    }

    /// One 20 ms tick toward `target`; returns `(from, to)` so a mixer can ramp
    /// across the frame instead of clicking.
    pub(crate) fn tick(&mut self, target: f32) -> (f32, f32) {
        let target = if target.is_finite() {
            target.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let from = self.lowered;
        let rate = if target > from { ATTACK } else { RELEASE };
        let mut to = from + (target - from) * rate;
        if (to - target).abs() < 0.001 {
            to = target;
        }
        self.lowered = to;
        (from, to)
    }

    pub(crate) fn reset(&mut self) {
        self.lowered = 0.0;
    }
}

/// The user's attenuation choice. `strength` is the fraction other applications are
/// lowered by while ducking (`0.5`: half their volume), as Discord's slider means it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Config {
    pub enabled: bool,
    pub strength: f32,
    /// Discord's "When I speak" as well as "When others speak".
    pub duck_when_self_talks: bool,
}

impl Default for Config {
    fn default() -> Self {
        // Discord ships attenuation on at 50%; RustCord must not change other
        // applications' volumes until the setting exists and the user can see it,
        // so the unwired default is off.
        Self {
            enabled: false,
            strength: 0.5,
            duck_when_self_talks: false,
        }
    }
}

impl Config {
    /// How much to lower right now, before ramping.
    pub(crate) fn target(self, others_talking: bool, self_talking: bool) -> f32 {
        if !self.enabled || !(others_talking || (self.duck_when_self_talks && self_talking)) {
            return 0.0;
        }
        if self.strength.is_finite() {
            self.strength.clamp(0.0, 1.0)
        } else {
            0.0
        }
    }
}

/// One application audio session as a backend lists it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Session {
    /// Stable for the session's lifetime (endpoint + session instance on Windows);
    /// a restarted application gets a new key and a fresh original volume.
    pub key: String,
    pub pid: u32,
    /// Current session volume, `0.0..=1.0`.
    pub volume: f32,
    /// The shared system-sounds session, which belongs to no application.
    pub system_sounds: bool,
}

/// Where session volumes are read and written. The Windows implementation is
/// [`WindowsSessions`]; tests use a fake, so restore behaviour is proven without
/// touching a real mixer.
pub(crate) trait SessionVolumes {
    fn sessions(&mut self) -> Result<Vec<Session>, String>;
    fn set_volume(&mut self, key: &str, volume: f32) -> Result<(), String>;
}

/// A session this ducker has lowered: what to put back, and what it last set (so a
/// user's own change in between is recognised instead of overwritten).
struct LedgerEntry {
    original: f32,
    applied: f32,
    /// The user changed this session while it was ducked; leave it alone until the
    /// episode ends.
    user_owned: bool,
}

/// Volumes within this of each other count as the same (mixer rounding).
const EPSILON: f32 = 0.02;
/// Ticks (20 ms) between session polls while the gain is steady: catches an
/// application that starts playing mid-duck within about half a second, without
/// enumerating WASAPI sessions on every call tick.
const POLL_TICKS: u32 = 25;

/// Ducks other applications while the call talks. Owns the backend and the restore
/// ledger; dropping it restores. Not `Send` on Windows (COM apartment), so the
/// transport talks to it through [`DuckerThread`] instead of holding it across
/// an `await` in the call future.
pub(crate) struct Ducker<B: SessionVolumes> {
    backend: B,
    own_pid: u32,
    config: Config,
    ramp: Ramp,
    ledger: HashMap<String, LedgerEntry>,
    /// Sessions whose volume could not be set this episode (e.g. elevated apps);
    /// not retried until the episode ends, so one refusal cannot spam WASAPI.
    refused: HashSet<String>,
    /// Gain last pushed to sessions; `None` until the first poll.
    applied_gain: Option<f32>,
    ticks_since_poll: u32,
}

impl<B: SessionVolumes> Ducker<B> {
    pub(crate) fn new(backend: B, own_pid: u32, config: Config) -> Self {
        Self {
            backend,
            own_pid,
            config,
            ramp: Ramp::default(),
            ledger: HashMap::new(),
            refused: HashSet::new(),
            applied_gain: None,
            ticks_since_poll: POLL_TICKS,
        }
    }

    /// A settings change. Turning attenuation off restores at once rather than
    /// releasing slowly: the user just said stop.
    pub(crate) fn set_config(&mut self, config: Config) -> Result<(), String> {
        let was_enabled = self.config.enabled;
        self.config = config;
        if was_enabled && !config.enabled {
            return self.stop();
        }
        Ok(())
    }

    /// One 20 ms call tick. Errors are reported but never leave a session lowered
    /// without a ledger entry: a session is recorded before it is set, and a
    /// refused set drops only its own entry.
    pub(crate) fn tick(&mut self, others_talking: bool, self_talking: bool) -> Result<(), String> {
        let (_, lowered) = self
            .ramp
            .tick(self.config.target(others_talking, self_talking));
        let gain = 1.0 - lowered;
        self.ticks_since_poll = self.ticks_since_poll.saturating_add(1);
        let gain_moved = self
            .applied_gain
            .is_none_or(|applied| (applied - gain).abs() > 0.01);
        if !gain_moved && self.ticks_since_poll < POLL_TICKS {
            return Ok(());
        }
        if gain >= 1.0 && self.ledger.is_empty() {
            // Nothing ducked and nothing to restore: do not enumerate sessions at
            // all while nobody talks (the common case, every call).
            self.applied_gain = Some(gain);
            self.ticks_since_poll = 0;
            return Ok(());
        }
        self.ticks_since_poll = 0;
        let sessions = self.backend.sessions()?;
        if gain >= 1.0 {
            // The release finished: put everything back exactly and end the episode.
            self.restore(&sessions)?;
            self.applied_gain = Some(1.0);
            return Ok(());
        }
        self.applied_gain = Some(gain);
        self.apply(&sessions, gain)
    }

    /// Call ended, or attenuation switched off: restore everything now.
    pub(crate) fn stop(&mut self) -> Result<(), String> {
        self.ramp.reset();
        self.applied_gain = None;
        self.ticks_since_poll = POLL_TICKS;
        if self.ledger.is_empty() {
            self.refused.clear();
            return Ok(());
        }
        let sessions = self.backend.sessions()?;
        self.restore(&sessions)
    }

    /// Sessions currently lowered (or awaiting a restore retry).
    #[cfg(test)]
    pub(crate) fn ducked(&self) -> usize {
        self.ledger.len()
    }

    fn apply(&mut self, sessions: &[Session], gain: f32) -> Result<(), String> {
        let mut first_error = None;
        let present: HashSet<&str> = sessions.iter().map(|s| s.key.as_str()).collect();
        // A session that ended while ducked is gone with its volume; forgetting it
        // is the restore. A reused pid arrives under a new key.
        self.ledger.retain(|key, _| present.contains(key.as_str()));
        for session in sessions {
            if session.pid == 0 || session.pid == self.own_pid || session.system_sounds {
                continue;
            }
            if !session.volume.is_finite() || self.refused.contains(&session.key) {
                continue;
            }
            let entry = self
                .ledger
                .entry(session.key.clone())
                .or_insert(LedgerEntry {
                    original: session.volume.clamp(0.0, 1.0),
                    applied: session.volume.clamp(0.0, 1.0),
                    user_owned: false,
                });
            if entry.user_owned {
                continue;
            }
            if (session.volume - entry.applied).abs() > EPSILON {
                // Changed under us (the user, or the application itself): adopt
                // what is heard now and stop touching this session this episode.
                entry.original = session.volume.clamp(0.0, 1.0);
                entry.applied = entry.original;
                entry.user_owned = true;
                continue;
            }
            let wanted = (entry.original * gain).clamp(0.0, 1.0);
            if (wanted - session.volume).abs() <= EPSILON {
                entry.applied = session.volume;
                continue;
            }
            match self.backend.set_volume(&session.key, wanted) {
                Ok(()) => entry.applied = wanted,
                Err(error) => {
                    // Never applied, nothing to restore for this session; the
                    // others stay ducked (one elevated app must not undo the rest).
                    if (entry.applied - entry.original).abs() <= EPSILON {
                        self.ledger.remove(&session.key);
                    }
                    self.refused.insert(session.key.clone());
                    first_error.get_or_insert(error);
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    fn restore(&mut self, sessions: &[Session]) -> Result<(), String> {
        let by_key: HashMap<&str, &Session> =
            sessions.iter().map(|s| (s.key.as_str(), s)).collect();
        let mut first_error = None;
        let mut done = Vec::new();
        for (key, entry) in &self.ledger {
            let Some(session) = by_key.get(key.as_str()) else {
                done.push(key.clone()); // Ended while ducked: nothing to put back.
                continue;
            };
            if entry.user_owned || (session.volume - entry.applied).abs() > EPSILON {
                // The user set this volume themselves; restoring over it would be
                // the one change they did not ask for.
                done.push(key.clone());
                continue;
            }
            if (session.volume - entry.original).abs() <= 0.001 {
                done.push(key.clone());
                continue;
            }
            match self.backend.set_volume(key, entry.original) {
                Ok(()) => done.push(key.clone()),
                // Kept in the ledger: the next stop/drop retries instead of
                // forgetting a volume that is still lowered.
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        for key in done {
            self.ledger.remove(&key);
        }
        if self.ledger.is_empty() {
            self.refused.clear();
        }
        first_error.map_or(Ok(()), Err)
    }
}

impl<B: SessionVolumes> Drop for Ducker<B> {
    fn drop(&mut self) {
        // Fail-safe: a ducker that goes away (call teardown, panic unwind) puts
        // every volume back. Best effort only; there is nobody left to report to.
        if !self.ledger.is_empty() {
            match self.stop() {
                Ok(()) => {}
                Err(error) => {
                    log::warn!("attenuation: could not restore every volume on drop ({error})")
                }
            }
        }
    }
}

/// Windows WASAPI session volumes: every active render endpoint's sessions, through
/// `ISimpleAudioVolume`. Interfaces are cached from the last enumeration so setting
/// a volume does not re-enumerate; a failed set evicts its cache entry.
#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
pub(crate) struct WindowsSessions {
    /// Whether this object initialised COM and must uninitialise it on drop.
    com_owned: bool,
    volumes: HashMap<String, windows::Win32::Media::Audio::ISimpleAudioVolume>,
    _not_send: std::marker::PhantomData<*mut ()>,
}

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
impl WindowsSessions {
    pub(crate) fn new() -> Result<Self, String> {
        use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
        // SAFETY: plain COM initialisation on the calling thread; the result says
        // whether this object owns the matching CoUninitialize.
        let result = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        // S_OK / S_FALSE: initialised (or already, by us earlier) and owed an
        // uninitialise. RPC_E_CHANGED_MODE: the thread already has an apartment;
        // WASAPI calls still work there, and uninitialising would be wrong.
        let com_owned = result.is_ok();
        if !com_owned && result != windows::Win32::Foundation::RPC_E_CHANGED_MODE {
            return Err(format!("COM could not start for attenuation ({result:?})"));
        }
        Ok(Self {
            com_owned,
            volumes: HashMap::new(),
            _not_send: std::marker::PhantomData,
        })
    }

    fn enumerate(&mut self) -> Result<Vec<Session>, String> {
        use windows::{
            Win32::{
                Media::Audio::*,
                System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree},
            },
            core::{Interface, PWSTR},
        };
        // A PWSTR Windows allocated: read it, then free it with CoTaskMemFree.
        let take = |text: PWSTR| -> String {
            // SAFETY: WASAPI returned a NUL-terminated string it allocated.
            let value = unsafe { text.to_string() }.unwrap_or_default();
            // SAFETY: the same allocation, freed exactly once here.
            unsafe { CoTaskMemFree(Some(text.0.cast())) };
            value
        };
        // SAFETY: standard WASAPI enumeration; every interface stays on this
        // thread, and per-endpoint/per-session failures skip that item instead of
        // failing the whole list (a session can end mid-enumeration).
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .map_err(|e| format!("audio devices could not be listed ({e})"))?;
            let devices = enumerator
                .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
                .map_err(|e| format!("audio outputs could not be listed ({e})"))?;
            let mut sessions = Vec::new();
            let mut volumes = HashMap::new();
            let mut inspected = 0_u32;
            let mut failure = None;
            for index in 0..devices
                .GetCount()
                .map_err(|e| format!("audio outputs could not be counted ({e})"))?
            {
                let listed = (|| -> windows::core::Result<Vec<(Session, ISimpleAudioVolume)>> {
                    let device = devices.Item(index)?;
                    let device_id = take(device.GetId()?);
                    let manager = device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None)?;
                    let list = manager.GetSessionEnumerator()?;
                    let mut found = Vec::new();
                    for at in 0..list.GetCount()? {
                        let Ok(control) = list.GetSession(at) else {
                            continue;
                        };
                        let Ok(control2) = control.cast::<IAudioSessionControl2>() else {
                            continue;
                        };
                        if control2.GetState().ok() == Some(AudioSessionStateExpired) {
                            continue;
                        }
                        let (Ok(pid), Ok(instance)) = (
                            control2.GetProcessId(),
                            control2.GetSessionInstanceIdentifier(),
                        ) else {
                            continue;
                        };
                        let Ok(volume) = control.cast::<ISimpleAudioVolume>() else {
                            continue;
                        };
                        let Ok(level) = volume.GetMasterVolume() else {
                            continue;
                        };
                        found.push((
                            Session {
                                key: format!("{device_id}|{}", take(instance)),
                                pid,
                                volume: level,
                                system_sounds: control2.IsSystemSoundsSession().0 == 0,
                            },
                            volume,
                        ));
                    }
                    Ok(found)
                })();
                match listed {
                    Ok(found) => {
                        inspected += 1;
                        for (session, volume) in found {
                            volumes.insert(session.key.clone(), volume);
                            sessions.push(session);
                        }
                    }
                    Err(error) => failure = Some(error),
                }
            }
            // Failing every output is an error, not "nothing is playing": treating
            // it as empty would forget ducked sessions without restoring them.
            if inspected == 0 {
                if let Some(error) = failure {
                    return Err(format!("audio sessions could not be listed ({error})"));
                }
            }
            self.volumes = volumes;
            Ok(sessions)
        }
    }
}

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
impl SessionVolumes for WindowsSessions {
    fn sessions(&mut self) -> Result<Vec<Session>, String> {
        self.enumerate()
    }

    fn set_volume(&mut self, key: &str, volume: f32) -> Result<(), String> {
        let Some(interface) = self.volumes.get(key) else {
            return Err("the audio session is gone".to_string());
        };
        // SAFETY: the cached interface from the last enumeration, on its thread;
        // a null event context means no notification identity is claimed.
        unsafe { interface.SetMasterVolume(volume.clamp(0.0, 1.0), std::ptr::null()) }.map_err(
            |e| {
                self.volumes.remove(key);
                format!("a session volume could not be set ({e})")
            },
        )
    }
}

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
impl Drop for WindowsSessions {
    fn drop(&mut self) {
        self.volumes.clear();
        if self.com_owned {
            // SAFETY: balances this object's CoInitializeEx, after its interfaces
            // are released above.
            unsafe { windows::Win32::System::Com::CoUninitialize() };
        }
    }
}

/// The ducker on its own thread: the COM apartment, the cached WASAPI
/// interfaces and the restore ledger never leave that thread, so the call
/// future only holds a channel sender and stays `Send`. Dropping the handle
/// asks the thread to stop, which restores every lowered volume, and joins
/// it, so restore still happens before the call teardown returns.
#[cfg(target_os = "windows")]
pub(crate) struct DuckerThread {
    commands: std::sync::mpsc::SyncSender<DuckerCommand>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(target_os = "windows")]
enum DuckerCommand {
    Config(Config),
    Tick { others_talking: bool, self_talking: bool },
    Stop,
}

#[cfg(target_os = "windows")]
impl DuckerThread {
    pub(crate) fn new() -> Self {
        // Bounded: ticks arrive every 20 ms and a slow WASAPI poll must not
        // queue them up; a dropped tick is covered by the next one.
        let (commands, inbox) = std::sync::mpsc::sync_channel::<DuckerCommand>(2);
        let thread = std::thread::Builder::new()
            .name("rustcord-attenuation".to_string())
            .spawn(move || {
                let Ok(sessions) = WindowsSessions::new() else {
                    return;
                };
                let mut ducker = Ducker::new(sessions, std::process::id(), Config::default());
                while let Ok(command) = inbox.recv() {
                    match command {
                        DuckerCommand::Config(config) => {
                            let _ = ducker.set_config(config);
                        }
                        DuckerCommand::Tick { others_talking, self_talking } => {
                            let _ = ducker.tick(others_talking, self_talking);
                        }
                        DuckerCommand::Stop => break,
                    }
                }
                // Explicit stop (and the drop after it) restores everything.
                let _ = ducker.stop();
            })
            .ok();
        Self { commands, thread }
    }

    pub(crate) fn set_config(&self, config: Config) {
        // Rare and must not be lost behind queued ticks: block briefly.
        let _ = self.commands.send(DuckerCommand::Config(config));
    }

    pub(crate) fn tick(&self, others_talking: bool, self_talking: bool) {
        let _ = self.commands.try_send(DuckerCommand::Tick { others_talking, self_talking });
    }
}

#[cfg(target_os = "windows")]
impl Drop for DuckerThread {
    fn drop(&mut self) {
        let _ = self.commands.send(DuckerCommand::Stop);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    /// A fake mixer shared with the test, so volumes can be inspected (and changed
    /// "by the user") while the ducker owns its backend handle.
    #[derive(Clone, Default)]
    struct Fake {
        sessions: Rc<RefCell<Vec<Session>>>,
        fail_set: Rc<RefCell<HashSet<String>>>,
        fail_list: Rc<RefCell<bool>>,
        sets: Rc<RefCell<Vec<(String, f32)>>>,
    }

    impl Fake {
        fn with(sessions: Vec<Session>) -> Self {
            Self {
                sessions: Rc::new(RefCell::new(sessions)),
                ..Default::default()
            }
        }
        fn volume(&self, key: &str) -> f32 {
            self.sessions
                .borrow()
                .iter()
                .find(|s| s.key == key)
                .unwrap()
                .volume
        }
        fn user_sets(&self, key: &str, volume: f32) {
            self.sessions
                .borrow_mut()
                .iter_mut()
                .find(|s| s.key == key)
                .unwrap()
                .volume = volume;
        }
    }

    impl SessionVolumes for Fake {
        fn sessions(&mut self) -> Result<Vec<Session>, String> {
            if *self.fail_list.borrow() {
                return Err("listing failed".to_string());
            }
            Ok(self.sessions.borrow().clone())
        }
        fn set_volume(&mut self, key: &str, volume: f32) -> Result<(), String> {
            if self.fail_set.borrow().contains(key) {
                return Err(format!("{key} refused"));
            }
            self.sets.borrow_mut().push((key.to_string(), volume));
            let mut sessions = self.sessions.borrow_mut();
            let session = sessions.iter_mut().find(|s| s.key == key).ok_or("gone")?;
            session.volume = volume;
            Ok(())
        }
    }

    fn session(key: &str, pid: u32, volume: f32) -> Session {
        Session {
            key: key.to_string(),
            pid,
            volume,
            system_sounds: false,
        }
    }

    fn on(strength: f32) -> Config {
        Config {
            enabled: true,
            strength,
            duck_when_self_talks: false,
        }
    }

    /// Tick until the ramp settles (attack/release are exponential).
    fn settle<B: SessionVolumes>(ducker: &mut Ducker<B>, others: bool) {
        for _ in 0..200 {
            ducker.tick(others, false).unwrap();
        }
    }

    #[test]
    fn other_applications_duck_while_others_talk_and_restore_after() {
        let fake = Fake::with(vec![
            session("game", 42, 0.8),
            session("music", 43, 0.4),
            session("rustcord", 7, 0.9),
            Session {
                system_sounds: true,
                ..session("system", 0, 0.6)
            },
        ]);
        let mut ducker = Ducker::new(fake.clone(), 7, on(0.5));
        settle(&mut ducker, false);
        assert_eq!(fake.volume("game"), 0.8, "nobody talking: untouched");
        assert!(
            fake.sets.borrow().is_empty(),
            "and not even enumerated into sets"
        );
        settle(&mut ducker, true);
        assert!(
            (fake.volume("game") - 0.4).abs() < EPSILON,
            "{}",
            fake.volume("game")
        );
        assert!((fake.volume("music") - 0.2).abs() < EPSILON);
        assert_eq!(
            fake.volume("rustcord"),
            0.9,
            "our own playback is never ducked"
        );
        assert_eq!(fake.volume("system"), 0.6, "system sounds are never ducked");
        settle(&mut ducker, false);
        assert_eq!(fake.volume("game"), 0.8, "restored exactly");
        assert_eq!(fake.volume("music"), 0.4);
        assert_eq!(ducker.ducked(), 0);
    }

    #[test]
    fn toggle_off_call_end_and_drop_all_restore_immediately() {
        for ending in ["toggle", "stop", "drop"] {
            let fake = Fake::with(vec![session("game", 42, 0.8)]);
            let mut ducker = Ducker::new(fake.clone(), 7, on(0.75));
            settle(&mut ducker, true);
            assert!(fake.volume("game") < 0.3, "{ending}: ducked first");
            match ending {
                "toggle" => ducker
                    .set_config(Config {
                        enabled: false,
                        ..on(0.75)
                    })
                    .unwrap(),
                "stop" => ducker.stop().unwrap(),
                _ => drop(ducker),
            }
            assert_eq!(fake.volume("game"), 0.8, "{ending} restores");
        }
    }

    #[test]
    fn a_users_own_change_while_ducked_is_never_stomped_or_restored_over() {
        let fake = Fake::with(vec![session("game", 42, 0.8), session("music", 43, 0.8)]);
        let mut ducker = Ducker::new(fake.clone(), 7, on(0.5));
        settle(&mut ducker, true);
        fake.user_sets("game", 0.65);
        settle(&mut ducker, true);
        assert_eq!(fake.volume("game"), 0.65, "left where the user put it");
        settle(&mut ducker, false);
        assert_eq!(
            fake.volume("game"),
            0.65,
            "and not restored over their change"
        );
        assert_eq!(
            fake.volume("music"),
            0.8,
            "the untouched one still restores"
        );
    }

    #[test]
    fn a_refused_session_does_not_block_or_undo_the_others() {
        let fake = Fake::with(vec![
            session("elevated", 42, 0.8),
            session("music", 43, 0.8),
        ]);
        fake.fail_set.borrow_mut().insert("elevated".to_string());
        let mut ducker = Ducker::new(fake.clone(), 7, on(0.5));
        // The refusal is reported, once per episode rather than every tick.
        let mut errors = 0;
        for _ in 0..200 {
            if ducker.tick(true, false).is_err() {
                errors += 1;
            }
        }
        assert_eq!(errors, 1);
        assert_eq!(fake.volume("elevated"), 0.8);
        assert!((fake.volume("music") - 0.4).abs() < EPSILON);
        settle(&mut ducker, false);
        assert_eq!(fake.volume("music"), 0.8);
        assert_eq!(ducker.ducked(), 0, "nothing is left lowered or forgotten");
    }

    #[test]
    fn a_failed_restore_is_kept_and_retried_not_forgotten() {
        let fake = Fake::with(vec![session("game", 42, 0.8)]);
        let mut ducker = Ducker::new(fake.clone(), 7, on(0.5));
        settle(&mut ducker, true);
        fake.fail_set.borrow_mut().insert("game".to_string());
        assert!(ducker.stop().is_err());
        assert_eq!(ducker.ducked(), 1, "still owed a restore");
        fake.fail_set.borrow_mut().clear();
        ducker.stop().unwrap();
        assert_eq!(fake.volume("game"), 0.8);
        assert_eq!(ducker.ducked(), 0);
    }

    #[test]
    fn listing_failure_never_forgets_a_ducked_session() {
        let fake = Fake::with(vec![session("game", 42, 0.8)]);
        let mut ducker = Ducker::new(fake.clone(), 7, on(0.5));
        settle(&mut ducker, true);
        *fake.fail_list.borrow_mut() = true;
        assert!(ducker.stop().is_err());
        assert_eq!(ducker.ducked(), 1);
        *fake.fail_list.borrow_mut() = false;
        ducker.stop().unwrap();
        assert_eq!(fake.volume("game"), 0.8);
    }

    #[test]
    fn sessions_that_start_or_end_mid_duck_are_handled() {
        let fake = Fake::with(vec![session("game", 42, 0.8)]);
        let mut ducker = Ducker::new(fake.clone(), 7, on(0.5));
        settle(&mut ducker, true);
        // A new application starts while ducked: it ducks from its own volume.
        fake.sessions.borrow_mut().push(session("browser", 44, 0.6));
        settle(&mut ducker, true);
        assert!((fake.volume("browser") - 0.3).abs() < EPSILON);
        // The game ends while ducked; the browser still restores afterwards.
        fake.sessions.borrow_mut().retain(|s| s.key != "game");
        settle(&mut ducker, false);
        assert_eq!(fake.volume("browser"), 0.6);
        assert_eq!(ducker.ducked(), 0);
    }

    #[test]
    fn self_talk_only_ducks_when_asked_and_strength_is_clamped() {
        assert_eq!(on(0.5).target(false, true), 0.0);
        assert_eq!(
            Config {
                duck_when_self_talks: true,
                ..on(0.5)
            }
            .target(false, true),
            0.5
        );
        assert_eq!(on(7.0).target(true, false), 1.0);
        assert_eq!(on(f32::NAN).target(true, false), 0.0);
        assert_eq!(
            Config::default().target(true, false),
            0.0,
            "off until wired and chosen"
        );
    }

    #[test]
    fn the_ramp_attacks_fast_and_releases_slowly() {
        let mut ramp = Ramp::default();
        let (from, to) = ramp.tick(0.5);
        assert_eq!((from, to), (0.0, 0.25));
        for _ in 0..20 {
            ramp.tick(0.5);
        }
        assert_eq!(ramp.lowered(), 0.5);
        let (_, first_release) = ramp.tick(0.0);
        assert!(
            first_release > 0.44 && first_release < 0.5,
            "{first_release}"
        );
        for _ in 0..200 {
            ramp.tick(0.0);
        }
        assert_eq!(ramp.lowered(), 0.0);
        ramp.tick(f32::NAN);
        assert_eq!(ramp.lowered(), 0.0, "a nonsense target lowers nothing");
    }
}
