use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tracing::warn;

const SCHEMA_VERSION: u32 = 1;
const UNKNOWN_PREVIOUS_VERSION: &str = "unknown";
#[cfg(test)]
const MAX_SUMMARY_CHARS: usize = 2_000;
const MAX_SEND_FAILURES_PER_START: u8 = 2;

const V0_7_1_SUMMARY: &str = "**音葉 v0.7.1 にアップデートしました**\n・手持ちの音声・動画ファイルを再生できるようになりました（`/play` に添付、またはメッセージを右クリック →「アプリ」→「音葉で再生」）\n・操作パネルは 1 枚だけになりました。曲を追加してもパネルは増えません\n・バグや細かい使い勝手を修正しました";
const V0_7_2_SUMMARY: &str = "**音葉 v0.7.2 にアップデートしました**\n・再生が終わると、流した曲の一覧ページを開けるようになりました\n・ニコニコ動画と Twitch を再生できるようになりました\n・曲が途中で止まったとき、続きから自動で再開するようになりました\n・バグや細かい使い勝手を修正しました";
const RELEASE_SUMMARIES: &[(&str, &str)] = &[
    ("0.7.1", V0_7_1_SUMMARY),
    ("0.7.2", V0_7_2_SUMMARY),
    ("0.7.3", V0_7_2_SUMMARY),
];

#[derive(Clone)]
pub(crate) struct UpdateNotes {
    path: PathBuf,
    current_version: Option<String>,
    state: Arc<Mutex<State>>,
}

#[derive(Default)]
struct State {
    initialized: bool,
    ready_guilds_without_records_are_unknown: bool,
    guild_versions: HashMap<String, String>,
    in_flight: HashSet<String>,
    failed_attempts: HashMap<String, u8>,
}

#[derive(Debug, Deserialize, Serialize)]
struct UpdateNoticeFile {
    schema_version: u32,
    guild_versions: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct UpdateNoticeClaim {
    guild_id: u64,
    version: String,
    key: String,
    pub content: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum UpdateNoticeDecision {
    NoSummary,
    NoPreviousVersion,
    AlreadyAnnounced,
    Announce,
}

pub(crate) fn release_version(build_version: Option<&str>) -> Option<String> {
    let version = build_version?.strip_prefix('v').unwrap_or(build_version?);
    let version = version.split(['-', '+']).next()?;
    let mut components = version.split('.');
    for _ in 0..3 {
        let component = components.next()?;
        if component.is_empty() || !component.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
    }
    if components.next().is_some() {
        return None;
    }
    Some(version.to_owned())
}

pub(crate) fn summary_for(version: &str) -> Option<&'static str> {
    RELEASE_SUMMARIES
        .iter()
        .find_map(|(summary_version, summary)| (*summary_version == version).then_some(*summary))
}

pub(crate) fn update_notice_decision(
    previous_version: Option<&str>,
    current_version: Option<&str>,
) -> UpdateNoticeDecision {
    let Some(current_version) = current_version.filter(|version| summary_for(version).is_some())
    else {
        return UpdateNoticeDecision::NoSummary;
    };
    match previous_version {
        None => UpdateNoticeDecision::NoPreviousVersion,
        Some(previous) if already_announced_for(previous, current_version) => {
            UpdateNoticeDecision::AlreadyAnnounced
        }
        Some(_) => UpdateNoticeDecision::Announce,
    }
}

fn already_announced_for(previous_version: &str, current_version: &str) -> bool {
    previous_version == current_version
        || (current_version == "0.7.3" && previous_version == "0.7.2")
}

pub(crate) fn should_mention_here(is_administrator: bool, can_mention_everyone: bool) -> bool {
    is_administrator || can_mention_everyone
}

impl UpdateNotes {
    pub(crate) fn new(path: PathBuf, build_version: Option<&str>) -> Self {
        let current_version = release_version(build_version);
        let state = match load_state(&path) {
            Ok(Some(file)) if file.schema_version == SCHEMA_VERSION => State {
                guild_versions: file.guild_versions.into_iter().collect(),
                ..State::default()
            },
            Ok(Some(file)) => {
                warn!(
                    schema_version = file.schema_version,
                    "ignoring unsupported update notice state"
                );
                State {
                    ready_guilds_without_records_are_unknown: false,
                    ..State::default()
                }
            }
            Ok(None) => State {
                ready_guilds_without_records_are_unknown: true,
                ..State::default()
            },
            Err(_) => {
                warn!("ignoring damaged update notice state");
                State {
                    ready_guilds_without_records_are_unknown: false,
                    ..State::default()
                }
            }
        };
        Self {
            path,
            current_version,
            state: Arc::new(Mutex::new(state)),
        }
    }

    pub(crate) async fn initialize_ready(&self, guild_ids: impl IntoIterator<Item = u64>) {
        let mut state = self.state.lock().await;
        if state.initialized {
            return;
        }
        state.initialized = true;
        let Some(version) = self.current_version.as_deref() else {
            return;
        };
        let ready_guilds_are_unknown = state.ready_guilds_without_records_are_unknown;
        for guild_id in guild_ids {
            let key = guild_id.to_string();
            state.guild_versions.entry(key).or_insert_with(|| {
                if ready_guilds_are_unknown {
                    UNKNOWN_PREVIOUS_VERSION.to_owned()
                } else {
                    version.to_owned()
                }
            });
        }
        self.persist_locked(&state);
    }

    pub(crate) async fn record_new_guild(&self, guild_id: u64) {
        let Some(version) = self.current_version.as_deref() else {
            return;
        };
        let mut state = self.state.lock().await;
        state
            .guild_versions
            .insert(guild_id.to_string(), version.to_owned());
        self.persist_locked(&state);
    }

    pub(crate) async fn remove_guild(&self, guild_id: u64) {
        let mut state = self.state.lock().await;
        let id = guild_id.to_string();
        state.guild_versions.remove(&id);
        let prefix = format!("{id}:");
        state.in_flight.retain(|key| !key.starts_with(&prefix));
        state
            .failed_attempts
            .retain(|key, _| !key.starts_with(&prefix));
        if self.current_version.is_some() {
            self.persist_locked(&state);
        }
    }

    pub(crate) async fn claim(&self, guild_id: u64) -> Option<UpdateNoticeClaim> {
        let version = self.current_version.as_deref()?;
        let content = summary_for(version)?.to_owned();
        let mut state = self.state.lock().await;
        let id = guild_id.to_string();
        let previous_version = state.guild_versions.get(&id).map(String::as_str);
        if update_notice_decision(previous_version, Some(version)) != UpdateNoticeDecision::Announce
        {
            return None;
        }
        let key = format!("{id}:{version}");
        if state.in_flight.contains(&key)
            || state.failed_attempts.get(&key).copied().unwrap_or_default()
                >= MAX_SEND_FAILURES_PER_START
        {
            return None;
        }
        state.in_flight.insert(key.clone());
        Some(UpdateNoticeClaim {
            guild_id,
            version: version.to_owned(),
            key,
            content,
        })
    }

    pub(crate) async fn sent(&self, claim: UpdateNoticeClaim) {
        let mut state = self.state.lock().await;
        if !state.in_flight.remove(&claim.key) {
            return;
        }
        state
            .guild_versions
            .insert(claim.guild_id.to_string(), claim.version);
        state.failed_attempts.remove(&claim.key);
        self.persist_locked(&state);
    }

    pub(crate) async fn failed(&self, claim: UpdateNoticeClaim) {
        let mut state = self.state.lock().await;
        if !state.in_flight.remove(&claim.key) {
            return;
        }
        let attempts = state.failed_attempts.entry(claim.key).or_default();
        *attempts = attempts.saturating_add(1);
    }

    fn persist_locked(&self, state: &State) {
        let file = UpdateNoticeFile {
            schema_version: SCHEMA_VERSION,
            guild_versions: state
                .guild_versions
                .iter()
                .map(|(guild_id, version)| (guild_id.clone(), version.clone()))
                .collect(),
        };
        if write_state(&self.path, &file).is_err() {
            warn!("failed to persist update notice state");
        }
    }
}

fn load_state(path: &Path) -> io::Result<Option<UpdateNoticeFile>> {
    let payload = match fs::read(path) {
        Ok(payload) => payload,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let file: UpdateNoticeFile = serde_json::from_slice(&payload)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok(Some(file))
}

fn write_state(path: &Path, state: &UpdateNoticeFile) -> io::Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    let payload = serde_json::to_vec(state).map_err(io::Error::other)?;
    let temporary = path.with_extension(format!("tmp-{}", std::process::id()));
    let result = (|| {
        let mut file = fs::File::create(&temporary)?;
        file.write_all(&payload)?;
        file.sync_all()?;
        fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    use super::*;

    static NEXT_TEST_PATH: AtomicU64 = AtomicU64::new(0);

    fn test_path(name: &str) -> PathBuf {
        let id = NEXT_TEST_PATH.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "wotoha-update-notices-{name}-{}-{id}.json",
            std::process::id()
        ))
    }

    #[test]
    fn release_versions_strip_prefix_and_development_suffixes() {
        assert_eq!(
            release_version(Some("v0.7.1-review+sha")),
            Some("0.7.1".to_owned())
        );
        assert_eq!(
            release_version(Some("0.7.1+local")),
            Some("0.7.1".to_owned())
        );
        assert_eq!(release_version(Some("0.7.1")), Some("0.7.1".to_owned()));
        assert_eq!(release_version(None), None);
        assert_eq!(release_version(Some("local")), None);
        assert_eq!(release_version(Some("0.7")), None);
    }

    #[test]
    fn summary_version_and_discord_length_are_valid() {
        for (version, summary) in RELEASE_SUMMARIES {
            assert_eq!(release_version(Some(version)), Some((*version).to_owned()));
            assert!(summary.chars().count() <= MAX_SUMMARY_CHARS);
            if *version == "0.7.3" {
                assert_eq!(*summary, V0_7_2_SUMMARY);
            } else {
                assert!(
                    summary.starts_with(&format!("**音葉 v{version} にアップデートしました**"))
                );
            }
        }
        assert_eq!(
            V0_7_1_SUMMARY,
            "**音葉 v0.7.1 にアップデートしました**\n・手持ちの音声・動画ファイルを再生できるようになりました（`/play` に添付、またはメッセージを右クリック →「アプリ」→「音葉で再生」）\n・操作パネルは 1 枚だけになりました。曲を追加してもパネルは増えません\n・バグや細かい使い勝手を修正しました"
        );
        assert_eq!(summary_for("0.7.1"), Some(V0_7_1_SUMMARY));
        assert_eq!(
            V0_7_2_SUMMARY,
            "**音葉 v0.7.2 にアップデートしました**\n・再生が終わると、流した曲の一覧ページを開けるようになりました\n・ニコニコ動画と Twitch を再生できるようになりました\n・曲が途中で止まったとき、続きから自動で再開するようになりました\n・バグや細かい使い勝手を修正しました"
        );
        assert_eq!(summary_for("0.7.2"), Some(V0_7_2_SUMMARY));
        assert_eq!(summary_for("0.7.3"), Some(V0_7_2_SUMMARY));
        assert_eq!(
            release_version(Some("v0.7.1-review")),
            Some("0.7.1".to_owned())
        );
        assert_eq!(
            update_notice_decision(None, Some("0.7.1")),
            UpdateNoticeDecision::NoPreviousVersion
        );
        assert_eq!(
            update_notice_decision(Some(UNKNOWN_PREVIOUS_VERSION), Some("0.7.1")),
            UpdateNoticeDecision::Announce
        );
        assert_eq!(
            update_notice_decision(Some("0.7.1"), Some("0.7.1")),
            UpdateNoticeDecision::AlreadyAnnounced
        );
        assert_eq!(
            update_notice_decision(Some("0.7.0"), Some("0.7.1")),
            UpdateNoticeDecision::Announce
        );
        assert_eq!(
            update_notice_decision(Some("0.7.0"), Some("0.8.0")),
            UpdateNoticeDecision::NoSummary
        );
        assert_eq!(
            update_notice_decision(Some(UNKNOWN_PREVIOUS_VERSION), Some("0.7.3")),
            UpdateNoticeDecision::Announce
        );
        assert_eq!(
            update_notice_decision(Some("0.7.1"), Some("0.7.3")),
            UpdateNoticeDecision::Announce
        );
        assert_eq!(
            update_notice_decision(Some("0.7.2"), Some("0.7.3")),
            UpdateNoticeDecision::AlreadyAnnounced
        );
        assert_eq!(
            update_notice_decision(Some("0.7.3"), Some("0.7.3")),
            UpdateNoticeDecision::AlreadyAnnounced
        );
        assert_eq!(
            update_notice_decision(Some("0.7.0"), None),
            UpdateNoticeDecision::NoSummary
        );
    }

    #[test]
    fn permission_controls_only_the_here_mention() {
        assert!(should_mention_here(true, false));
        assert!(should_mention_here(false, true));
        assert!(!should_mention_here(false, false));
    }

    #[tokio::test]
    async fn first_start_records_ready_guilds_as_unknown_and_new_guilds_as_current() {
        let path = test_path("first-start");
        let notes = UpdateNotes::new(path.clone(), Some("v0.7.1-review"));
        notes.initialize_ready([11, 12]).await;
        assert!(notes.claim(11).await.is_some());
        assert!(notes.claim(12).await.is_some());

        notes.record_new_guild(13).await;
        assert!(notes.claim(13).await.is_none());
        let persisted = fs::read_to_string(&path).unwrap();
        assert!(persisted.contains("\"11\""));
        assert!(persisted.contains(UNKNOWN_PREVIOUS_VERSION));
        assert!(persisted.contains("\"13\":\"0.7.1\""));
        let _ = fs::remove_file(path);
    }

    #[tokio::test]
    async fn release_without_a_summary_keeps_guilds_eligible_for_a_later_summary() {
        let path = test_path("no-summary");
        let local = UpdateNotes::new(path.clone(), None);
        local.initialize_ready([21]).await;
        local.record_new_guild(22).await;
        assert!(local.claim(21).await.is_none());
        assert!(!path.exists());

        let released = UpdateNotes::new(path.clone(), Some("0.7.1"));
        released.initialize_ready([21]).await;
        assert!(released.claim(21).await.is_some());
        let _ = fs::remove_file(path);
    }

    #[tokio::test]
    async fn successful_notice_is_persisted_across_restarts_and_skipped_versions() {
        let path = test_path("restart");
        fs::write(
            &path,
            br#"{"schema_version":1,"guild_versions":{"31":"0.6.0"}}"#,
        )
        .unwrap();
        let notes = UpdateNotes::new(path.clone(), Some("v0.7.1+sha"));
        notes.initialize_ready([31]).await;
        let claim = notes.claim(31).await.unwrap();
        notes.sent(claim).await;

        let restarted = UpdateNotes::new(path.clone(), Some("0.7.1"));
        restarted.initialize_ready([31]).await;
        assert!(restarted.claim(31).await.is_none());
        assert!(restarted.claim(32).await.is_none());
        restarted.record_new_guild(32).await;
        assert!(restarted.claim(32).await.is_none());
        let _ = fs::remove_file(path);
    }

    #[tokio::test]
    async fn v0_7_2_notice_is_sent_once_for_unknown_and_v0_7_1_only() {
        let path = test_path("v0-7-2");
        fs::write(
            &path,
            br#"{"schema_version":1,"guild_versions":{"81":"unknown","82":"0.7.1","83":"0.7.2"}}"#,
        )
        .unwrap();
        let notes = UpdateNotes::new(path.clone(), Some("0.7.2"));
        notes.initialize_ready([81, 82, 83]).await;

        for guild_id in [81, 82] {
            let claim = notes
                .claim(guild_id)
                .await
                .expect("prior version should receive the v0.7.2 summary");
            assert_eq!(claim.content, V0_7_2_SUMMARY);
            assert!(notes.claim(guild_id).await.is_none());
            notes.sent(claim).await;
            assert!(notes.claim(guild_id).await.is_none());
        }

        assert!(notes.claim(83).await.is_none());
        let _ = fs::remove_file(path);
    }

    #[tokio::test]
    async fn v0_7_3_reuses_v0_7_2_notice_only_for_unannounced_guilds() {
        let path = test_path("v0-7-3");
        fs::write(
            &path,
            br#"{"schema_version":1,"guild_versions":{"91":"unknown","92":"0.7.1","93":"0.7.2","94":"0.7.3"}}"#,
        )
        .unwrap();
        let notes = UpdateNotes::new(path.clone(), Some("0.7.3"));
        notes.initialize_ready([91, 92, 93, 94]).await;

        for guild_id in [91, 92] {
            let claim = notes
                .claim(guild_id)
                .await
                .expect("guild needs v0.7.2 notice");
            assert_eq!(claim.content, V0_7_2_SUMMARY);
            notes.sent(claim).await;
            assert!(notes.claim(guild_id).await.is_none());
        }
        assert!(notes.claim(93).await.is_none());
        assert!(notes.claim(94).await.is_none());

        notes.record_new_guild(95).await;
        assert!(notes.claim(95).await.is_none());
        let _ = fs::remove_file(path);
    }

    #[tokio::test]
    async fn startup_history_decisions_cover_first_start_offline_join_damage_and_later_release() {
        let path = test_path("history");

        // A release without a summary still records pre-existing guilds as unknown.
        let old_release = UpdateNotes::new(path.clone(), Some("0.7.0"));
        old_release.initialize_ready([70]).await;
        assert!(old_release.claim(70).await.is_none());
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .contains("\"70\":\"unknown\"")
        );

        // On restart, the old record gets the new summary; a server that joined
        // while the Bot was offline is first recorded as current and gets none.
        let upgraded = UpdateNotes::new(path.clone(), Some("0.7.1"));
        upgraded.initialize_ready([70, 71]).await;
        let claim = upgraded.claim(70).await.unwrap();
        assert!(
            claim
                .content
                .starts_with("**音葉 v0.7.1 にアップデートしました**")
        );
        upgraded.sent(claim).await;
        assert!(upgraded.claim(70).await.is_none());
        assert!(upgraded.claim(71).await.is_none());

        // A guild joining while this version runs is recorded as current.
        upgraded.record_new_guild(72).await;
        assert!(upgraded.claim(72).await.is_none());

        let damaged_path = test_path("history-damaged");
        fs::write(&damaged_path, b"damaged").unwrap();
        let damaged = UpdateNotes::new(damaged_path.clone(), Some("0.7.1"));
        damaged.initialize_ready([73]).await;
        assert!(damaged.claim(73).await.is_none());

        let _ = fs::remove_file(path);
        let _ = fs::remove_file(damaged_path);
    }

    #[tokio::test]
    async fn concurrent_claims_send_once_and_a_failed_claim_gets_one_retry() {
        let path = test_path("claims");
        fs::write(
            &path,
            br#"{"schema_version":1,"guild_versions":{"41":"0.7.0"}}"#,
        )
        .unwrap();
        let notes = UpdateNotes::new(path.clone(), Some("0.7.1"));
        notes.initialize_ready([41]).await;
        let (first, second) = tokio::join!(notes.claim(41), notes.claim(41));
        let first = first.or(second).unwrap();
        assert!(notes.claim(41).await.is_none());
        notes.failed(first).await;
        let retry = notes.claim(41).await.unwrap();
        notes.failed(retry).await;
        assert!(notes.claim(41).await.is_none());
        let _ = fs::remove_file(path);
    }

    #[tokio::test]
    async fn damaged_file_is_replaced_without_repeating_within_the_run() {
        let path = test_path("damaged");
        fs::write(&path, b"not json").unwrap();
        let notes = UpdateNotes::new(path.clone(), Some("0.7.1"));
        notes.initialize_ready([51]).await;
        assert!(notes.claim(51).await.is_none());
        let restarted = UpdateNotes::new(path.clone(), Some("0.7.1"));
        restarted.initialize_ready([51]).await;
        assert!(restarted.claim(51).await.is_none());
        let _ = fs::remove_file(path);
    }

    #[tokio::test]
    async fn unsupported_schema_marks_ready_guilds_as_current() {
        let path = test_path("unsupported");
        fs::write(
            &path,
            br#"{"schema_version":999,"guild_versions":{"54":"0.6.0"}}"#,
        )
        .unwrap();
        let notes = UpdateNotes::new(path.clone(), Some("0.7.1"));
        notes.initialize_ready([54]).await;
        assert!(notes.claim(54).await.is_none());
        let persisted: UpdateNoticeFile =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            persisted.guild_versions.get("54").map(String::as_str),
            Some("0.7.1")
        );
        let _ = fs::remove_file(path);
    }

    #[tokio::test]
    async fn removing_a_guild_removes_its_record() {
        let path = test_path("remove-guild");
        let notes = UpdateNotes::new(path.clone(), Some("0.7.1"));
        notes.initialize_ready([61]).await;
        notes.remove_guild(61).await;
        assert_eq!(
            update_notice_decision(None, Some("0.7.1")),
            UpdateNoticeDecision::NoPreviousVersion
        );
        let persisted: UpdateNoticeFile =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(!persisted.guild_versions.contains_key("61"));
        let _ = fs::remove_file(path);
    }
}
