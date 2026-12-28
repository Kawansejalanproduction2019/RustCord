// RustCord's own (MIT OR Apache-2.0). See crates/voice/NOTICE.md.
//! What the running share's system audio is actually doing (issue #665: Go Live
//! audio silently absent). Before this, a failed process loopback was only logged
//! and the share carried on with no sound while the UI still showed audio on.
//!
//! The capture publishes here; the application reads [`snapshot`] and warns the
//! user. One share runs at a time, and every capture gets a generation from
//! [`begin`], so a capture that ends late cannot overwrite the status of the one
//! that replaced it. Declared from `stream_mix` until `lib.rs`/`screen.rs` declare
//! and re-export it (see the integration note there).
use std::sync::{Mutex, PoisonError};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum State {
    /// The share did not ask for system audio (or no share is running).
    #[default]
    NotRequested,
    /// Capture is starting; not yet known to deliver.
    Starting,
    /// Capture is running.
    Live,
    /// Capture is running, but broader than asked (the shared application's sound
    /// alone could not be captured, so every application but RustCord is heard).
    Degraded,
    /// Capture failed; the share continues with no system audio until retried.
    Failed,
    /// Capture ended with its share.
    Stopped,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub state: State,
    /// Why it failed or degraded, in words for the user; `None` otherwise.
    pub reason: Option<String>,
    /// Which capture this describes (see [`begin`]).
    pub generation: u64,
    /// Increments each time a failure/degradation episode begins, so the UI warns
    /// once per episode instead of on every poll.
    pub episode: u64,
}

static STATUS: Mutex<Status> = Mutex::new(Status {
    state: State::NotRequested,
    reason: None,
    generation: 0,
    episode: 0,
});

fn lock() -> std::sync::MutexGuard<'static, Status> {
    STATUS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The current share-audio status, for the UI to poll.
pub fn snapshot() -> Status {
    lock().clone()
}

/// A new capture is starting (a share, or a change of source/audio): returns its
/// generation, which every later publish for this capture must carry.
pub(crate) fn begin() -> u64 {
    let mut status = lock();
    status.generation += 1;
    status.state = State::Starting;
    status.reason = None;
    status.generation
}

/// The share asked for no system audio. Bumps the generation so a previous
/// capture's late failure cannot warn about a share that wants silence.
pub(crate) fn not_requested() {
    let mut status = lock();
    status.generation += 1;
    status.state = State::NotRequested;
    status.reason = None;
}

/// Capture is delivering. Only from `Starting`: a failure already published for
/// this generation is not papered over by a late "started".
pub(crate) fn live(generation: u64) {
    let mut status = lock();
    if status.generation == generation && status.state == State::Starting {
        status.state = State::Live;
        status.reason = None;
    }
}

/// Capture runs, but broader than asked. A later failure still replaces this.
pub(crate) fn degraded(generation: u64, reason: String) {
    let mut status = lock();
    if status.generation == generation && matches!(status.state, State::Starting | State::Live) {
        status.state = State::Degraded;
        status.reason = Some(reason);
        status.episode += 1;
    }
}

/// Capture failed. The first failure of a generation wins: it carries the native
/// cause, where a later generic "could not start" would lose it.
pub(crate) fn failed(generation: u64, reason: String) {
    let mut status = lock();
    if status.generation == generation
        && matches!(
            status.state,
            State::Starting | State::Live | State::Degraded
        )
    {
        status.state = State::Failed;
        status.reason = Some(reason);
        status.episode += 1;
    }
}

/// Capture ended with its share. A published failure is kept until the next
/// capture begins, so the warning is not erased by the teardown it caused.
pub(crate) fn stopped(generation: u64) {
    let mut status = lock();
    if status.generation == generation && status.state != State::Failed {
        status.state = State::Stopped;
        status.reason = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The registry is process-global; these tests drive it in one sequence each
    // and only assert relative transitions, so parallel tests cannot rely on
    // absolute generations. Serialize them on the status lock's behalf.
    static SERIAL: Mutex<()> = Mutex::new(());

    #[test]
    fn a_failure_is_published_once_with_its_first_cause() {
        let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let generation = begin();
        assert_eq!(snapshot().state, State::Starting);
        let episode = snapshot().episode;
        failed(
            generation,
            "process loopback refused (0x80070005)".to_string(),
        );
        failed(generation, "System audio could not start".to_string());
        let status = snapshot();
        assert_eq!(status.state, State::Failed);
        assert_eq!(
            status.reason.as_deref(),
            Some("process loopback refused (0x80070005)")
        );
        assert_eq!(status.episode, episode + 1, "one warning per episode");
        // Teardown does not erase the failure the user must see.
        stopped(generation);
        assert_eq!(snapshot().state, State::Failed);
        // Nor does a late "started" from the same capture.
        live(generation);
        assert_eq!(snapshot().state, State::Failed);
    }

    #[test]
    fn a_replaced_captures_late_failure_cannot_warn_about_the_new_one() {
        let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let old = begin();
        let new = begin();
        failed(old, "old capture died".to_string());
        assert_eq!(snapshot().state, State::Starting);
        live(new);
        assert_eq!(snapshot().state, State::Live);
        stopped(old);
        assert_eq!(snapshot().state, State::Live);
        stopped(new);
        assert_eq!(snapshot().state, State::Stopped);
    }

    #[test]
    fn degradation_warns_but_a_later_failure_replaces_it() {
        let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let generation = begin();
        degraded(generation, "every application is heard".to_string());
        assert_eq!(snapshot().state, State::Degraded);
        live(generation);
        assert_eq!(
            snapshot().state,
            State::Degraded,
            "still broader than asked"
        );
        failed(generation, "loopback died".to_string());
        assert_eq!(snapshot().state, State::Failed);
        not_requested();
        assert_eq!(snapshot().state, State::NotRequested);
        failed(generation, "late".to_string());
        assert_eq!(snapshot().state, State::NotRequested);
    }
}
