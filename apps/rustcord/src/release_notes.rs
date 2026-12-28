//! What the "What's New" window (`ui::whats_new`) says about this version.
//!
//! Rewritten for every release, betas too, in the commit that raises the
//! version (a test fails until it is). Keep it short: the three to six changes
//! people will notice, one plain sentence each. Everything else, and who made
//! it, belongs in the release notes on GitHub, which the window links to.
//!
//! The texts go through `i18n::tr`: with an entry in `i18n/<locale>.json` they
//! are shown in that language, and in English without one.

/// The headings of Discord's change logs, each in its colour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // (Not every release has all of them.)
pub enum Kind {
    New,
    Improved,
    Fixed,
}

pub struct Section {
    pub kind: Kind,
    /// Each change: what it is, and a sentence about it.
    pub changes: &'static [(&'static str, &'static str)],
}

pub struct ReleaseNotes {
    /// The version they are for: with any other one running, nothing shows.
    pub version: &'static str,
    /// The release day: year, month, day.
    pub date: (i32, u32, u32),
    pub sections: &'static [Section],
}

pub const NOTES: ReleaseNotes = ReleaseNotes {
    version: "0.4.62-fork.9",
    date: (2026, 12, 29),
    sections: &[
        Section {
            kind: Kind::New,
            changes: &[
                ("Plugins can decorate voice rows.", "Plugin API v2 adds voice decoration with settings; the voice-tags example shows server tags and elapsed time."),
                ("Eight new voice effect presets.", "More built-in voice styles to pick from, alongside the existing effects."),
                ("Claim quest rewards in the app.", "Finished quests can be claimed from the Quests page, and QuestHelper reminds you about unclaimed rewards."),
                ("Push-to-talk, properly set up.", "A settings panel for push-to-talk, with a release delay and a separate push-to-mute key."),
            ],
        },
        Section {
            kind: Kind::Fixed,
            changes: &[
                ("Voice channel timer matches Discord.", "The header timer reads Discord's session start time, and per-person timers are gone."),
                ("Quest claim captcha stays in the app.", "When Discord asks for a captcha to claim a reward, solve it in RustCord and the claim is sent again."),
                ("Voice Tags stays on.", "The bundled plugin no longer disables itself in a real voice list, and plugin errors say why."),
            ],
        },
    ],
};

#[cfg(test)]
mod tests {
    use super::*;

    /// A new version comes with its own notes.
    #[test]
    fn they_are_this_versions() {
        assert_eq!(NOTES.version, env!("CARGO_PKG_VERSION"), "write what's new in this version in release_notes.rs");
        let (year, month, day) = NOTES.date;
        assert!(chrono::NaiveDate::from_ymd_opt(year, month, day).is_some());
    }

    #[test]
    fn they_stay_short() {
        let changes = || NOTES.sections.iter().flat_map(|s| s.changes);
        assert!((1..=7).contains(&changes().count()), "only the most important changes");
        for (what, about) in changes() {
            assert!(!what.is_empty() && what.len() <= 50, "{what}");
            assert!(about.len() <= 120, "{about}");
        }
    }
}
