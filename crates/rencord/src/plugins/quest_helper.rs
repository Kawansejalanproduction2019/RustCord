//! QuestHelper: reminds you when a finished quest's reward is waiting to be
//! claimed, filtered by quest and reward kind. It never watches, plays,
//! streams or claims anything for you: claiming stays an explicit click on
//! the Quests page. The list itself comes from Discord's `GET /quests/@me`
//! (see `discord::commerce`); this plugin only classifies and filters it.

use crate::{Category, Plugin, PluginMeta, PluginSettings, SettingDef};
use discord::commerce::{Quest, QuestList};

pub const ID: &str = "QuestHelper";

/// What a quest asks you to do, from its main task's type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskKind {
    WatchVideo,
    PlayGame,
    Stream,
    Other,
}

/// What a quest gives, from its first reward's type (Discord's numbering:
/// 3 collectible, 4 Orbs, 5 fractional premium).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RewardKind {
    Orbs,
    Nitro,
    Decoration,
    Other,
}

pub fn task_kind(quest: &Quest) -> TaskKind {
    match quest.task().map(|t| t.kind.as_str()) {
        Some(k) if k.starts_with("WATCH_VIDEO") => TaskKind::WatchVideo,
        Some(k) if k.starts_with("STREAM") => TaskKind::Stream,
        Some(k) if k.starts_with("PLAY") => TaskKind::PlayGame,
        _ => TaskKind::Other,
    }
}

pub fn reward_kind(quest: &Quest) -> RewardKind {
    match quest.reward().map(|r| r.kind) {
        Some(4) => RewardKind::Orbs,
        Some(5) => RewardKind::Nitro,
        Some(3) => RewardKind::Decoration,
        _ => RewardKind::Other,
    }
}

/// Finished, with the reward still waiting for an explicit claim.
pub fn claimable(quest: &Quest) -> bool {
    quest.completed() && !quest.claimed()
}

/// One quest as the reminder logic sees it.
#[derive(Clone, Debug, PartialEq)]
pub struct QuestSummary {
    pub name: String,
    pub task: TaskKind,
    pub reward: RewardKind,
    /// Progress on the main task, 0..=1.
    pub progress: f32,
    pub claimable: bool,
}

pub fn summary(quest: &Quest) -> QuestSummary {
    QuestSummary {
        name: quest.config.messages.quest_name.clone(),
        task: task_kind(quest),
        reward: reward_kind(quest),
        progress: if quest.completed() { 1.0 } else { quest.progress() },
        claimable: claimable(quest),
    }
}

/// Which finished quests are worth a reminder. Kinds with no toggle
/// (`Other`: reward codes, in-game items, achievements) always pass, so a
/// filter can only silence the kinds it names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Filters {
    pub remind: bool,
    pub watch_video: bool,
    pub play_game: bool,
    pub stream: bool,
    pub orbs: bool,
    pub nitro: bool,
    pub decoration: bool,
}

impl Default for Filters {
    fn default() -> Self {
        Self { remind: true, watch_video: true, play_game: true, stream: true, orbs: true, nitro: true, decoration: true }
    }
}

impl Filters {
    pub fn from_settings(settings: &PluginSettings) -> Self {
        Self {
            remind: settings.bool("remindClaimable"),
            watch_video: settings.bool("watchVideo"),
            play_game: settings.bool("playGame"),
            stream: settings.bool("stream"),
            orbs: settings.bool("orbs"),
            nitro: settings.bool("nitro"),
            decoration: settings.bool("decoration"),
        }
    }

    pub fn matches(&self, quest: &Quest) -> bool {
        let task_ok = match task_kind(quest) {
            TaskKind::WatchVideo => self.watch_video,
            TaskKind::PlayGame => self.play_game,
            TaskKind::Stream => self.stream,
            TaskKind::Other => true,
        };
        let reward_ok = match reward_kind(quest) {
            RewardKind::Orbs => self.orbs,
            RewardKind::Nitro => self.nitro,
            RewardKind::Decoration => self.decoration,
            RewardKind::Other => true,
        };
        task_ok && reward_ok
    }
}

/// The quests to remind about now: claimable and inside the filters.
pub fn reminders<'a>(list: &'a QuestList, filters: &Filters) -> Vec<&'a Quest> {
    if !filters.remind {
        return Vec::new();
    }
    list.quests.iter().filter(|q| claimable(q) && filters.matches(q)).collect()
}

pub struct QuestHelper;

impl Plugin for QuestHelper {
    fn meta(&self) -> PluginMeta {
        PluginMeta {
            id: ID,
            name: ID,
            description: "Reminds you when a finished quest's reward is waiting to be claimed, so it does not sit unclaimed. Choose which quest and reward kinds to hear about. It never watches, plays, streams or claims anything for you: claiming is still your own click on the Quests page.",
            authors: &["RustCord"],
            vencord_equivalent: None,
            default_enabled: false,
            category: Category::Utility,
        }
    }

    fn settings(&self) -> Vec<SettingDef> {
        vec![
            SettingDef::bool("remindClaimable", "Remind me about unclaimed rewards", "Show a reminder when a finished quest's reward is waiting to be claimed.", true),
            SettingDef::bool("watchVideo", "Video quests", "Remind me about quests finished by watching a video.", true),
            SettingDef::bool("playGame", "Play quests", "Remind me about quests finished by playing a game.", true),
            SettingDef::bool("stream", "Stream quests", "Remind me about quests finished by streaming to a friend.", true),
            SettingDef::bool("orbs", "Orbs rewards", "Remind me when the waiting reward is Orbs.", true),
            SettingDef::bool("nitro", "Nitro rewards", "Remind me when the waiting reward is Nitro time.", true),
            SettingDef::bool("decoration", "Decoration rewards", "Remind me when the waiting reward is an avatar decoration or other collectible.", true),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shape `GET /quests/@me` answers with (only the fields RustCord
    /// reads), one quest per task/reward pairing that matters here.
    fn fixture() -> QuestList {
        serde_json::from_value(serde_json::json!({
            "quests": [
                {
                    "id": "101",
                    "traffic_metadata_sealed": "sealed-video",
                    "config": {
                        "expires_at": "2027-01-01T00:00:00+00:00",
                        "messages": { "quest_name": "Watch the trailer", "game_title": "Example" },
                        "task_config_v2": { "join_operator": "or", "tasks": {
                            "WATCH_VIDEO": { "type": "WATCH_VIDEO", "target": 30 }
                        } },
                        "rewards_config": { "rewards": [
                            { "type": 4, "orb_quantity": 700, "messages": { "name": "700 Orbs" } }
                        ] }
                    },
                    "user_status": {
                        "enrolled_at": "2026-12-28T00:00:00+00:00",
                        "completed_at": "2026-12-28T00:01:00+00:00",
                        "claimed_at": null,
                        "progress": { "WATCH_VIDEO": { "value": 30 } }
                    }
                },
                {
                    "id": "102",
                    "config": {
                        "messages": { "quest_name": "Play the game", "game_title": "Example" },
                        "task_config_v2": { "join_operator": "or", "tasks": {
                            "PLAY_ON_DESKTOP": { "type": "PLAY_ON_DESKTOP", "target": 900 }
                        } },
                        "rewards_config": { "rewards": [
                            { "type": 3, "messages": { "name": "Example Decoration" } }
                        ] }
                    },
                    "user_status": {
                        "enrolled_at": "2026-12-28T00:00:00+00:00",
                        "completed_at": null,
                        "claimed_at": null,
                        "progress": { "PLAY_ON_DESKTOP": { "value": 450 } }
                    }
                },
                {
                    "id": "103",
                    "config": {
                        "messages": { "quest_name": "Stream the game", "game_title": "Example" },
                        "task_config_v2": { "join_operator": "or", "tasks": {
                            "STREAM_ON_DESKTOP": { "type": "STREAM_ON_DESKTOP", "target": 900 }
                        } },
                        "rewards_config": { "rewards": [
                            { "type": 5, "quantity": 3, "messages": { "name": "3 days of Nitro" } }
                        ] }
                    },
                    "user_status": {
                        "enrolled_at": "2026-12-28T00:00:00+00:00",
                        "completed_at": "2026-12-28T01:00:00+00:00",
                        "claimed_at": "2026-12-28T01:05:00+00:00",
                        "progress": { "STREAM_ON_DESKTOP": { "value": 900 } }
                    }
                },
                {
                    "id": "104",
                    "config": {
                        "messages": { "quest_name": "Watch on mobile", "game_title": "Example" },
                        "task_config_v2": { "join_operator": "or", "tasks": {
                            "WATCH_VIDEO_ON_MOBILE": { "type": "WATCH_VIDEO_ON_MOBILE", "target": 30 }
                        } },
                        "rewards_config": { "rewards": [
                            { "type": 1, "messages": { "name": "Example code" } }
                        ] }
                    },
                    "user_status": {
                        "enrolled_at": "2026-12-28T00:00:00+00:00",
                        "completed_at": "2026-12-28T02:00:00+00:00",
                        "claimed_at": null,
                        "progress": { "WATCH_VIDEO_ON_MOBILE": { "value": 30 } }
                    }
                }
            ],
            "excluded_quests": []
        }))
        .unwrap()
    }

    #[test]
    fn fixture_parses_and_classifies() {
        let list = fixture();
        assert_eq!(list.quests.len(), 4);
        let kinds: Vec<(TaskKind, RewardKind)> = list.quests.iter().map(|q| (task_kind(q), reward_kind(q))).collect();
        assert_eq!(
            kinds,
            vec![
                (TaskKind::WatchVideo, RewardKind::Orbs),
                (TaskKind::PlayGame, RewardKind::Decoration),
                (TaskKind::Stream, RewardKind::Nitro),
                (TaskKind::WatchVideo, RewardKind::Other),
            ]
        );
        assert_eq!(list.quests[0].traffic_metadata_sealed.as_deref(), Some("sealed-video"));
    }

    #[test]
    fn only_finished_unclaimed_quests_are_claimable() {
        let list = fixture();
        let claimable: Vec<bool> = list.quests.iter().map(claimable).collect();
        // Finished and unclaimed, still playing, already claimed, finished.
        assert_eq!(claimable, vec![true, false, false, true]);
        let half = summary(&list.quests[1]);
        assert!((half.progress - 0.5).abs() < 1e-6 && !half.claimable);
        assert_eq!(summary(&list.quests[0]).progress, 1.0);
    }

    #[test]
    fn reminder_filters_select_by_task_and_reward() {
        let list = fixture();
        let all = Filters::default();
        assert_eq!(reminders(&list, &all).len(), 2);

        let no_video = Filters { watch_video: false, ..all };
        assert!(reminders(&list, &no_video).is_empty());

        let no_orbs = Filters { orbs: false, ..all };
        let left = reminders(&list, &no_orbs);
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].config.messages.quest_name, "Watch on mobile");

        let muted = Filters { remind: false, ..all };
        assert!(reminders(&list, &muted).is_empty());
    }

    #[test]
    fn it_is_registered_once_and_off_by_default() {
        let mut found = crate::plugins::builtin().into_iter().map(|p| p.meta()).filter(|m| m.id == ID);
        assert!(!found.next().expect("registered").default_enabled);
        assert!(found.next().is_none());
    }
}
