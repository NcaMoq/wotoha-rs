use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use wotoha_contracts::{ChannelKey, GuildKey, PlaybackRestartSnapshot};

const SCHEMA_VERSION: u32 = 3;
const DEFAULT_STATE_FILE: &str = "/wotoha/reconnect.json";
type ReconnectEntry = (
    GuildKey,
    ChannelKey,
    Option<PlaybackRestartSnapshot>,
    Option<SavedPlayerPanel>,
);

#[derive(Clone)]
pub(crate) struct ReconnectStore {
    path: PathBuf,
}

#[derive(Debug, Deserialize, Serialize)]
struct ReconnectState {
    schema_version: u32,
    connections: Vec<StoredConnection>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct StoredConnection {
    guild_id: u64,
    channel_id: u64,
    #[serde(default)]
    playback: Option<StoredPlayback>,
    #[serde(default)]
    panel: Option<SavedPlayerPanel>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct SavedPlayerPanel {
    #[serde(with = "snowflake")]
    pub channel_id: u64,
    #[serde(with = "snowflake")]
    pub message_id: u64,
}

mod snowflake {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S>(value: &u64, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        value.to_string().serialize(serializer)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<u64, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        value.parse().map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct StoredPlayback {
    current_source_url: String,
    queued_source_urls: Vec<String>,
    position_millis: u64,
    looping: bool,
    #[serde(default)]
    shuffle_enabled: bool,
    automix_enabled: bool,
}

impl ReconnectStore {
    pub(crate) fn from_env() -> Self {
        let path = std::env::var_os("WOTOHA_RECONNECT_STATE_FILE")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_STATE_FILE));
        Self { path }
    }

    #[cfg(test)]
    fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub(crate) fn sidecar_path(&self, file_name: &str) -> PathBuf {
        self.path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .join(file_name)
    }

    pub(crate) fn save(&self, connections: &[ReconnectEntry]) -> io::Result<()> {
        if connections.is_empty() {
            return remove_if_exists(&self.path);
        }

        if let Some(parent) = self
            .path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)?;
        }

        let state = ReconnectState {
            schema_version: SCHEMA_VERSION,
            connections: connections
                .iter()
                .map(|(guild_id, channel_id, playback, panel)| StoredConnection {
                    guild_id: guild_id.get(),
                    channel_id: channel_id.get(),
                    playback: playback.as_ref().map(|snapshot| StoredPlayback {
                        current_source_url: snapshot.current_source_url.clone(),
                        queued_source_urls: snapshot.queued_source_urls.clone(),
                        position_millis: snapshot.position.as_millis().min(u64::MAX as u128) as u64,
                        looping: snapshot.looping,
                        shuffle_enabled: snapshot.shuffle_enabled,
                        automix_enabled: snapshot.automix_enabled,
                    }),
                    panel: *panel,
                })
                .collect(),
        };
        let payload = serde_json::to_vec(&state).map_err(io::Error::other)?;
        let temporary = temporary_path(&self.path);
        let write_result = (|| {
            let mut file = fs::File::create(&temporary)?;
            file.write_all(&payload)?;
            file.sync_all()?;
            fs::rename(&temporary, &self.path)
        })();
        if write_result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        write_result
    }

    /// Reads and removes the handoff before reconnecting so an ordinary disconnect later in this
    /// process cannot be resurrected by a stale file after a crash.
    pub(crate) fn take(&self) -> io::Result<Vec<ReconnectEntry>> {
        let payload = match fs::read(&self.path) {
            Ok(payload) => payload,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        remove_if_exists(&self.path)?;

        let state: ReconnectState = serde_json::from_slice(&payload)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        if !matches!(state.schema_version, 1 | 2 | SCHEMA_VERSION) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "unsupported reconnect state schema {}",
                    state.schema_version
                ),
            ));
        }

        Ok(state
            .connections
            .into_iter()
            .filter(|entry| entry.guild_id != 0 && entry.channel_id != 0)
            .map(|entry| {
                let playback = entry.playback.map(|snapshot| PlaybackRestartSnapshot {
                    current_source_url: snapshot.current_source_url,
                    queued_source_urls: snapshot.queued_source_urls,
                    position: std::time::Duration::from_millis(snapshot.position_millis),
                    looping: snapshot.looping,
                    shuffle_enabled: snapshot.shuffle_enabled,
                    automix_enabled: snapshot.automix_enabled,
                });
                (
                    GuildKey::new(entry.guild_id),
                    ChannelKey::new(entry.channel_id),
                    playback,
                    entry
                        .panel
                        .filter(|panel| panel.channel_id != 0 && panel.message_id != 0),
                )
            })
            .collect())
    }
}

pub fn reconnect_sidecar_path(file_name: &str) -> PathBuf {
    ReconnectStore::from_env().sidecar_path(file_name)
}

/// Writes a deterministic, network-free handoff used by the container smoke test.
/// It exercises the same atomic persistence path as production restart handling.
pub fn reconnect_self_check_write() -> io::Result<()> {
    let store = ReconnectStore::from_env();
    store.save(&[(
        GuildKey::new(7_001),
        ChannelKey::new(8_001),
        Some(PlaybackRestartSnapshot {
            current_source_url: "https://example.invalid/current".to_owned(),
            queued_source_urls: vec!["https://example.invalid/next".to_owned()],
            position: std::time::Duration::from_millis(12_345),
            looping: true,
            shuffle_enabled: false,
            automix_enabled: false,
        }),
        Some(SavedPlayerPanel {
            channel_id: 9_001,
            message_id: 10_001,
        }),
    )])
}

/// Reads and validates the deterministic handoff used by the container smoke test.
/// The normal one-shot consumption semantics are retained: successful reads remove the file.
pub fn reconnect_self_check_read() -> io::Result<()> {
    let store = ReconnectStore::from_env();
    let connections = store.take()?;
    let expected = vec![(
        GuildKey::new(7_001),
        ChannelKey::new(8_001),
        Some(PlaybackRestartSnapshot {
            current_source_url: "https://example.invalid/current".to_owned(),
            queued_source_urls: vec!["https://example.invalid/next".to_owned()],
            position: std::time::Duration::from_millis(12_345),
            looping: true,
            shuffle_enabled: false,
            automix_enabled: false,
        }),
        Some(SavedPlayerPanel {
            channel_id: 9_001,
            message_id: 10_001,
        }),
    )];
    if connections == expected {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "reconnect self-check state did not survive container recreation",
        ))
    }
}

fn temporary_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(DEFAULT_STATE_FILE);
    path.with_file_name(format!(".{name}.{}.tmp", std::process::id()))
}

fn remove_if_exists(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static NEXT_PATH: AtomicU64 = AtomicU64::new(1);

    fn test_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "wotoha-reconnect-{name}-{}-{}.json",
            std::process::id(),
            NEXT_PATH.fetch_add(1, Ordering::Relaxed),
        ))
    }

    #[test]
    fn save_then_take_is_one_shot() {
        let path = test_path("one-shot");
        let store = ReconnectStore::new(path.clone());
        let expected = vec![
            (GuildKey::new(10), ChannelKey::new(20), None, None),
            (
                GuildKey::new(30),
                ChannelKey::new(40),
                Some(PlaybackRestartSnapshot {
                    current_source_url: "https://example.com/current".to_owned(),
                    queued_source_urls: vec!["https://example.com/next".to_owned()],
                    position: std::time::Duration::from_millis(12_345),
                    looping: false,
                    shuffle_enabled: false,
                    automix_enabled: true,
                }),
                Some(SavedPlayerPanel {
                    channel_id: 41,
                    message_id: 42,
                }),
            ),
        ];

        store.save(&expected).unwrap();
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["schema_version"], 3);
        assert_eq!(saved["connections"][0]["panel"], serde_json::Value::Null);
        assert_eq!(saved["connections"][1]["panel"]["channel_id"], "41");
        assert_eq!(saved["connections"][1]["panel"]["message_id"], "42");
        assert_eq!(store.take().unwrap(), expected);
        assert!(store.take().unwrap().is_empty());
        assert!(!path.exists());
    }

    #[test]
    fn old_handoff_without_shuffle_mode_defaults_to_disabled() {
        let path = test_path("without-shuffle-field");
        fs::write(
            &path,
            br#"{"schema_version":2,"connections":[{"guild_id":30,"channel_id":40,"playback":{"current_source_url":"https://example.com/current","queued_source_urls":[],"position_millis":0,"looping":false,"automix_enabled":false}}]}"#,
        )
        .unwrap();
        let store = ReconnectStore::new(path.clone());

        let connections = store.take().unwrap();

        assert_eq!(
            connections[0]
                .2
                .as_ref()
                .map(|snapshot| snapshot.shuffle_enabled),
            Some(false)
        );
        assert_eq!(connections[0].3, None);
        assert!(!path.exists());
    }

    #[test]
    fn version_one_handoff_loads_without_panel_fields() {
        let path = test_path("version-one");
        fs::write(
            &path,
            br#"{"schema_version":1,"connections":[{"guild_id":50,"channel_id":60,"playback":{"current_source_url":"https://example.com/current","queued_source_urls":[],"position_millis":123,"looping":true,"automix_enabled":false}}]}"#,
        )
        .unwrap();
        let store = ReconnectStore::new(path.clone());

        let connections = store.take().unwrap();

        assert_eq!(connections.len(), 1);
        assert_eq!(connections[0].0, GuildKey::new(50));
        assert_eq!(connections[0].1, ChannelKey::new(60));
        assert_eq!(
            connections[0].2.as_ref().unwrap().position,
            std::time::Duration::from_millis(123)
        );
        assert_eq!(connections[0].3, None);
        assert!(!path.exists());
    }

    #[test]
    fn empty_save_removes_an_old_handoff() {
        let path = test_path("empty");
        let store = ReconnectStore::new(path.clone());
        store
            .save(&[(GuildKey::new(10), ChannelKey::new(20), None, None)])
            .unwrap();

        store.save(&[]).unwrap();

        assert!(!path.exists());
    }

    #[test]
    fn update_notice_sidecar_uses_the_reconnect_data_directory() {
        let path = test_path("sidecar");
        let store = ReconnectStore::new(path.clone());

        assert_eq!(
            store.sidecar_path("update-notices.json"),
            path.parent().unwrap().join("update-notices.json")
        );
    }

    #[test]
    fn malformed_handoff_is_consumed() {
        let path = test_path("malformed");
        fs::write(&path, b"not json").unwrap();
        let store = ReconnectStore::new(path.clone());

        assert_eq!(store.take().unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert!(!path.exists());
    }
}
