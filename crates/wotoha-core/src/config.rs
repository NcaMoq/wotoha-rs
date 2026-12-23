use std::{env, path::PathBuf, str::FromStr};

use thiserror::Error;

use crate::automix::AutoMixConfig;

const DEFAULT_LOG_DIR: &str = "/wotoha/logs";
const DEFAULT_LOG_FILE: &str = "wotoha-app.runtime.log";
const DEFAULT_RUST_LOG: &str = "info,wotoha_debug=info";
const DEFAULT_LOG_ANSI: bool = false;
const DEFAULT_PLAYBACK_VOLUME: f32 = 0.10;
const DEFAULT_LOUDNESS_NORMALIZATION_ENABLED: bool = false;
const DEFAULT_LOUDNESS_TARGET_LUFS: f32 = -16.0;
const DEFAULT_LOUDNESS_MAX_BOOST_DB: f32 = 6.0;
const DEFAULT_LOUDNESS_TRUE_PEAK_CEILING_DBTP: f32 = -2.0;
const DEFAULT_MAX_QUEUE_LEN: usize = 512;
const DEFAULT_MAX_PENDING_ENQUEUES: usize = 64;
const DEFAULT_AUTOMIX_ENABLED: bool = true;
const DEFAULT_AUTOMIX_V2_SHADOW_ENABLED: bool = false;
const DEFAULT_TELEMETRY_ENABLED: bool = false;
const DEFAULT_AUTOMIX_CROSSFADE_SECONDS: f32 = 8.0;
const DEFAULT_AUTOMIX_MAX_TEMPO_ADJUSTMENT: f32 = 0.06;
const DEFAULT_AUTOMIX_MIN_BEAT_CONFIDENCE: f32 = 0.70;
const DEFAULT_AUTOMIX_BEATMATCH_MIN_BEATS: usize = 8;
const DEFAULT_AUTOMIX_BEATMATCH_PREFERRED_BEATS: usize = 32;
const DEFAULT_AUTOMIX_BEATMATCH_MAX_BEATS: usize = 64;
const MAX_QUEUE_LEN_LIMIT: usize = 512;
const MAX_PENDING_ENQUEUES_LIMIT: usize = 64;
const MAX_PLAYBACK_VOLUME: f32 = 2.0;

#[derive(Clone, Debug)]
pub struct BotConfig {
    pub discord_token: String,
    pub telemetry_enabled: bool,
    pub logging: LogConfig,
    pub playback: PlaybackConfig,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LogConfig {
    pub directory: PathBuf,
    pub file_name: String,
    pub file_enabled: bool,
    pub rust_log: String,
    pub ansi: bool,
}

impl LogConfig {
    pub fn file_path(&self) -> PathBuf {
        self.directory.join(&self.file_name)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlaybackConfig {
    pub default_volume: f32,
    pub loudness: LoudnessConfig,
    pub max_queue_len: usize,
    pub max_pending_enqueues: usize,
    pub automix: AutoMixConfig,
    /// Observe the V2 transition planner alongside V1 without affecting playback.
    pub automix_v2_shadow_enabled: bool,
    /// Explicit V2 planner selection. The legacy shadow bool remains for
    /// backwards-compatible deployments and is used only when this is absent.
    pub automix_planner_mode: AutoMixPlannerMode,
    pub automix_beatmatch: BeatmatchBlendConfig,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum AutoMixPlannerMode {
    #[default]
    Legacy,
    Shadow,
    V2,
}

impl FromStr for AutoMixPlannerMode {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "legacy" => Ok(Self::Legacy),
            "shadow" => Ok(Self::Shadow),
            "v2" => Ok(Self::V2),
            _ => Err(value.to_owned()),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BeatmatchBlendConfig {
    pub min_beats: usize,
    pub preferred_beats: usize,
    pub max_beats: usize,
}

impl Default for BeatmatchBlendConfig {
    fn default() -> Self {
        Self {
            min_beats: DEFAULT_AUTOMIX_BEATMATCH_MIN_BEATS,
            preferred_beats: DEFAULT_AUTOMIX_BEATMATCH_PREFERRED_BEATS,
            max_beats: DEFAULT_AUTOMIX_BEATMATCH_MAX_BEATS,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct LoudnessConfig {
    pub enabled: bool,
    pub target_lufs: f32,
    pub max_boost_db: f32,
    pub true_peak_ceiling_dbtp: f32,
}

impl LoudnessConfig {
    /// Returns the production-equivalent loudness policy before explicit
    /// research-only overrides are applied.
    pub fn production_default() -> Self {
        Self {
            enabled: DEFAULT_LOUDNESS_NORMALIZATION_ENABLED,
            target_lufs: DEFAULT_LOUDNESS_TARGET_LUFS,
            max_boost_db: DEFAULT_LOUDNESS_MAX_BOOST_DB,
            true_peak_ceiling_dbtp: DEFAULT_LOUDNESS_TRUE_PEAK_CEILING_DBTP,
        }
    }
}

impl BotConfig {
    pub fn load() -> Result<Self, ConfigError> {
        let _ = dotenvy::from_filename(".env");

        Self::from_vars(|name| env::var(name).ok())
    }

    fn from_vars(get: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let discord_token = read_required_string(&get, "DISCORD_TOKEN")?;
        let telemetry_enabled =
            read_optional_bool(&get, "WOTOHA_TELEMETRY_ENABLED", DEFAULT_TELEMETRY_ENABLED)?;
        let log_dir = read_optional_string(&get, "WOTOHA_LOG_DIR", DEFAULT_LOG_DIR)?;
        let log_file = validate_log_file_name(read_optional_string(
            &get,
            "WOTOHA_LOG_FILE",
            DEFAULT_LOG_FILE,
        )?)?;
        let log_file_enabled = read_optional_bool(&get, "WOTOHA_LOG_FILE_ENABLED", true)?;
        let rust_log = read_optional_string(&get, "RUST_LOG", DEFAULT_RUST_LOG)?;
        let log_ansi = read_optional_bool(&get, "WOTOHA_LOG_ANSI", DEFAULT_LOG_ANSI)?;
        let max_queue_len = read_optional_usize(
            &get,
            "WOTOHA_MAX_QUEUE_LEN",
            DEFAULT_MAX_QUEUE_LEN,
            1,
            MAX_QUEUE_LEN_LIMIT,
        )?;
        let max_pending_enqueues = read_optional_usize(
            &get,
            "WOTOHA_MAX_PENDING_ENQUEUES",
            DEFAULT_MAX_PENDING_ENQUEUES,
            1,
            MAX_PENDING_ENQUEUES_LIMIT,
        )?;
        if max_pending_enqueues > max_queue_len {
            return Err(ConfigError::InvalidRelation {
                name: "WOTOHA_MAX_PENDING_ENQUEUES",
                value: max_pending_enqueues,
                related_name: "WOTOHA_MAX_QUEUE_LEN",
                related_value: max_queue_len,
            });
        }
        let default_volume = read_optional_f32(
            &get,
            "WOTOHA_DEFAULT_VOLUME",
            DEFAULT_PLAYBACK_VOLUME,
            0.0,
            MAX_PLAYBACK_VOLUME,
        )?;
        let loudness_enabled = read_optional_bool(
            &get,
            "WOTOHA_LOUDNESS_NORMALIZATION_ENABLED",
            DEFAULT_LOUDNESS_NORMALIZATION_ENABLED,
        )?;
        let loudness_target_lufs = read_optional_f32(
            &get,
            "WOTOHA_LOUDNESS_TARGET_LUFS",
            DEFAULT_LOUDNESS_TARGET_LUFS,
            -24.0,
            -8.0,
        )?;
        let loudness_max_boost_db = read_optional_f32(
            &get,
            "WOTOHA_LOUDNESS_MAX_BOOST_DB",
            DEFAULT_LOUDNESS_MAX_BOOST_DB,
            0.0,
            12.0,
        )?;
        let loudness_true_peak_ceiling_dbtp = read_optional_f32(
            &get,
            "WOTOHA_LOUDNESS_TRUE_PEAK_CEILING_DBTP",
            DEFAULT_LOUDNESS_TRUE_PEAK_CEILING_DBTP,
            -6.0,
            0.0,
        )?;
        let automix_enabled =
            read_optional_bool(&get, "WOTOHA_AUTOMIX_ENABLED", DEFAULT_AUTOMIX_ENABLED)?;
        let automix_v2_shadow_enabled = read_optional_bool(
            &get,
            "WOTOHA_AUTOMIX_V2_SHADOW_ENABLED",
            DEFAULT_AUTOMIX_V2_SHADOW_ENABLED,
        )?;
        let automix_planner_mode = match get("WOTOHA_AUTOMIX_PLANNER_MODE") {
            Some(value) => value
                .parse()
                .map_err(|value| ConfigError::InvalidPlannerMode { value })?,
            None if automix_v2_shadow_enabled => AutoMixPlannerMode::Shadow,
            None => AutoMixPlannerMode::Legacy,
        };
        let automix_beatmatch_min_beats = read_optional_usize(
            &get,
            "WOTOHA_AUTOMIX_BEATMATCH_MIN_BEATS",
            DEFAULT_AUTOMIX_BEATMATCH_MIN_BEATS,
            8,
            64,
        )?;
        let automix_beatmatch_preferred_beats = read_optional_usize(
            &get,
            "WOTOHA_AUTOMIX_BEATMATCH_PREFERRED_BEATS",
            DEFAULT_AUTOMIX_BEATMATCH_PREFERRED_BEATS,
            8,
            64,
        )?;
        let automix_beatmatch_max_beats = read_optional_usize(
            &get,
            "WOTOHA_AUTOMIX_BEATMATCH_MAX_BEATS",
            DEFAULT_AUTOMIX_BEATMATCH_MAX_BEATS,
            8,
            64,
        )?;
        if automix_beatmatch_min_beats > automix_beatmatch_preferred_beats {
            return Err(ConfigError::InvalidRelation {
                name: "WOTOHA_AUTOMIX_BEATMATCH_MIN_BEATS",
                value: automix_beatmatch_min_beats,
                related_name: "WOTOHA_AUTOMIX_BEATMATCH_PREFERRED_BEATS",
                related_value: automix_beatmatch_preferred_beats,
            });
        }
        if automix_beatmatch_preferred_beats > automix_beatmatch_max_beats {
            return Err(ConfigError::InvalidRelation {
                name: "WOTOHA_AUTOMIX_BEATMATCH_PREFERRED_BEATS",
                value: automix_beatmatch_preferred_beats,
                related_name: "WOTOHA_AUTOMIX_BEATMATCH_MAX_BEATS",
                related_value: automix_beatmatch_max_beats,
            });
        }
        let automix_crossfade_seconds = read_optional_f32(
            &get,
            "WOTOHA_AUTOMIX_CROSSFADE_SECONDS",
            DEFAULT_AUTOMIX_CROSSFADE_SECONDS,
            0.0,
            30.0,
        )?;
        let automix_max_tempo_adjustment = read_optional_f32(
            &get,
            "WOTOHA_AUTOMIX_MAX_TEMPO_ADJUSTMENT",
            DEFAULT_AUTOMIX_MAX_TEMPO_ADJUSTMENT,
            0.0,
            0.25,
        )?;
        let automix_min_beat_confidence = read_optional_f32(
            &get,
            "WOTOHA_AUTOMIX_MIN_BEAT_CONFIDENCE",
            DEFAULT_AUTOMIX_MIN_BEAT_CONFIDENCE,
            0.0,
            1.0,
        )?;

        Ok(Self {
            discord_token,
            telemetry_enabled,
            logging: LogConfig {
                directory: PathBuf::from(log_dir),
                file_name: log_file,
                file_enabled: log_file_enabled,
                rust_log,
                ansi: log_ansi,
            },
            playback: PlaybackConfig {
                default_volume,
                loudness: LoudnessConfig {
                    enabled: loudness_enabled,
                    target_lufs: loudness_target_lufs,
                    max_boost_db: loudness_max_boost_db,
                    true_peak_ceiling_dbtp: loudness_true_peak_ceiling_dbtp,
                },
                max_queue_len,
                max_pending_enqueues,
                automix: AutoMixConfig {
                    enabled: automix_enabled,
                    crossfade: std::time::Duration::from_secs_f32(automix_crossfade_seconds),
                    max_tempo_adjustment: automix_max_tempo_adjustment,
                    min_beat_confidence: automix_min_beat_confidence,
                },
                automix_v2_shadow_enabled,
                automix_planner_mode,
                automix_beatmatch: BeatmatchBlendConfig {
                    min_beats: automix_beatmatch_min_beats,
                    preferred_beats: automix_beatmatch_preferred_beats,
                    max_beats: automix_beatmatch_max_beats,
                },
            },
        })
    }
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("DISCORD_TOKEN is not set")]
    MissingDiscordToken,
    #[error("{name} is empty")]
    Empty { name: &'static str },
    #[error("{name} is not a valid boolean: {value}")]
    InvalidBool { name: &'static str, value: String },
    #[error("{name} is not a valid integer: {value}")]
    InvalidInteger { name: &'static str, value: String },
    #[error("{name} is not a valid number: {value}")]
    InvalidNumber { name: &'static str, value: String },
    #[error("{name} is out of range: {value} is outside {min}..={max}")]
    OutOfRange {
        name: &'static str,
        value: String,
        min: String,
        max: String,
    },
    #[error("{name} must be less than or equal to {related_name}: {value} > {related_value}")]
    InvalidRelation {
        name: &'static str,
        value: usize,
        related_name: &'static str,
        related_value: usize,
    },
    #[error("WOTOHA_LOG_FILE is not a plain file name: {value}")]
    InvalidLogFileName { value: String },
    #[error("WOTOHA_AUTOMIX_PLANNER_MODE is invalid: {value}")]
    InvalidPlannerMode { value: String },
}

fn read_required_string(
    get: &impl Fn(&str) -> Option<String>,
    name: &'static str,
) -> Result<String, ConfigError> {
    get(name)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .ok_or(match name {
            "DISCORD_TOKEN" => ConfigError::MissingDiscordToken,
            _ => ConfigError::Empty { name },
        })
}

fn read_optional_string(
    get: &impl Fn(&str) -> Option<String>,
    name: &'static str,
    default: &'static str,
) -> Result<String, ConfigError> {
    match get(name) {
        Some(value) => {
            let trimmed = value.trim().to_owned();
            if trimmed.is_empty() {
                Err(ConfigError::Empty { name })
            } else {
                Ok(trimmed)
            }
        }
        None => Ok(default.to_owned()),
    }
}

fn read_optional_bool(
    get: &impl Fn(&str) -> Option<String>,
    name: &'static str,
    default: bool,
) -> Result<bool, ConfigError> {
    let Some(value) = get(name) else {
        return Ok(default);
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(ConfigError::Empty { name });
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(ConfigError::InvalidBool {
            name,
            value: trimmed.to_owned(),
        }),
    }
}

fn read_optional_usize(
    get: &impl Fn(&str) -> Option<String>,
    name: &'static str,
    default: usize,
    min: usize,
    max: usize,
) -> Result<usize, ConfigError> {
    let Some(value) = get(name) else {
        return Ok(default);
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(ConfigError::Empty { name });
    }
    let parsed = trimmed
        .parse::<usize>()
        .map_err(|_| ConfigError::InvalidInteger {
            name,
            value: trimmed.to_owned(),
        })?;
    if parsed < min || parsed > max {
        return Err(ConfigError::OutOfRange {
            name,
            value: parsed.to_string(),
            min: min.to_string(),
            max: max.to_string(),
        });
    }
    Ok(parsed)
}

fn read_optional_f32(
    get: &impl Fn(&str) -> Option<String>,
    name: &'static str,
    default: f32,
    min: f32,
    max: f32,
) -> Result<f32, ConfigError> {
    let Some(value) = get(name) else {
        return Ok(default);
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(ConfigError::Empty { name });
    }
    let parsed = trimmed
        .parse::<f32>()
        .map_err(|_| ConfigError::InvalidNumber {
            name,
            value: trimmed.to_owned(),
        })?;
    if !parsed.is_finite() || parsed < min || parsed > max {
        return Err(ConfigError::OutOfRange {
            name,
            value: trimmed.to_owned(),
            min: min.to_string(),
            max: max.to_string(),
        });
    }
    Ok(parsed)
}

fn validate_log_file_name(value: String) -> Result<String, ConfigError> {
    let path = std::path::Path::new(&value);
    if path.components().count() != 1
        || value == "."
        || value == ".."
        || value.contains(['/', '\\'])
    {
        return Err(ConfigError::InvalidLogFileName { value });
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::{AutoMixPlannerMode, BeatmatchBlendConfig, BotConfig, ConfigError, LoudnessConfig};

    fn load_from(vars: &[(&str, &str)]) -> Result<BotConfig, ConfigError> {
        let vars = vars.iter().copied().collect::<HashMap<_, _>>();
        BotConfig::from_vars(|name| vars.get(name).map(|value| (*value).to_owned()))
    }

    #[test]
    fn fills_operational_defaults() {
        let config = load_from(&[("DISCORD_TOKEN", "token")]).unwrap();

        assert_eq!(config.discord_token, "token");
        assert!(!config.telemetry_enabled);
        assert_eq!(
            config.logging.directory,
            std::path::PathBuf::from("/wotoha/logs")
        );
        assert_eq!(config.logging.file_name, "wotoha-app.runtime.log");
        assert!(config.logging.file_enabled);
        assert_eq!(config.logging.rust_log, "info,wotoha_debug=info");
        assert!(!config.logging.ansi);
        assert_eq!(config.playback.default_volume, 0.10);
        assert!(!config.playback.loudness.enabled);
        assert_eq!(config.playback.loudness.target_lufs, -16.0);
        assert_eq!(config.playback.loudness.max_boost_db, 6.0);
        assert_eq!(config.playback.loudness.true_peak_ceiling_dbtp, -2.0);
        assert_eq!(config.playback.max_queue_len, 512);
        assert_eq!(config.playback.max_pending_enqueues, 64);
        assert!(config.playback.automix.enabled);
        assert_eq!(config.playback.automix.crossfade.as_secs_f32(), 8.0);
        assert!(!config.playback.automix_v2_shadow_enabled);
        assert_eq!(
            config.playback.automix_planner_mode,
            AutoMixPlannerMode::Legacy
        );
        assert_eq!(
            config.playback.automix_beatmatch,
            BeatmatchBlendConfig::default()
        );
    }

    #[test]
    fn reads_operational_environment_values() {
        let config = load_from(&[
            ("DISCORD_TOKEN", " token "),
            ("WOTOHA_TELEMETRY_ENABLED", "true"),
            ("WOTOHA_LOG_DIR", "/var/log/wotoha"),
            ("WOTOHA_LOG_FILE", "runtime.log"),
            ("WOTOHA_LOG_FILE_ENABLED", "false"),
            ("RUST_LOG", "warn,wotoha=debug"),
            ("WOTOHA_LOG_ANSI", "true"),
            ("WOTOHA_DEFAULT_VOLUME", "0.10"),
            ("WOTOHA_LOUDNESS_NORMALIZATION_ENABLED", "false"),
            ("WOTOHA_LOUDNESS_TARGET_LUFS", "-18.5"),
            ("WOTOHA_LOUDNESS_MAX_BOOST_DB", "3.0"),
            ("WOTOHA_LOUDNESS_TRUE_PEAK_CEILING_DBTP", "-1.5"),
            ("WOTOHA_MAX_QUEUE_LEN", "256"),
            ("WOTOHA_MAX_PENDING_ENQUEUES", "32"),
            ("WOTOHA_AUTOMIX_ENABLED", "false"),
            ("WOTOHA_AUTOMIX_V2_SHADOW_ENABLED", "true"),
            ("WOTOHA_AUTOMIX_CROSSFADE_SECONDS", "12.5"),
            ("WOTOHA_AUTOMIX_MAX_TEMPO_ADJUSTMENT", "0.08"),
            ("WOTOHA_AUTOMIX_MIN_BEAT_CONFIDENCE", "0.80"),
            ("WOTOHA_AUTOMIX_PLANNER_MODE", "v2"),
            ("WOTOHA_AUTOMIX_BEATMATCH_MIN_BEATS", "8"),
            ("WOTOHA_AUTOMIX_BEATMATCH_PREFERRED_BEATS", "16"),
            ("WOTOHA_AUTOMIX_BEATMATCH_MAX_BEATS", "64"),
        ])
        .unwrap();

        assert_eq!(config.discord_token, "token");
        assert!(config.telemetry_enabled);
        assert_eq!(
            config.logging.directory,
            std::path::PathBuf::from("/var/log/wotoha")
        );
        assert_eq!(config.logging.file_name, "runtime.log");
        assert!(!config.logging.file_enabled);
        assert_eq!(config.logging.rust_log, "warn,wotoha=debug");
        assert!(config.logging.ansi);
        assert_eq!(config.playback.default_volume, 0.10);
        assert!(!config.playback.loudness.enabled);
        assert_eq!(config.playback.loudness.target_lufs, -18.5);
        assert_eq!(config.playback.loudness.max_boost_db, 3.0);
        assert_eq!(config.playback.loudness.true_peak_ceiling_dbtp, -1.5);
        assert_eq!(config.playback.max_queue_len, 256);
        assert_eq!(config.playback.max_pending_enqueues, 32);
        assert!(!config.playback.automix.enabled);
        assert!(config.playback.automix_v2_shadow_enabled);
        assert_eq!(config.playback.automix.crossfade.as_secs_f32(), 12.5);
        assert_eq!(config.playback.automix.max_tempo_adjustment, 0.08);
        assert_eq!(config.playback.automix.min_beat_confidence, 0.80);
        assert_eq!(config.playback.automix_planner_mode, AutoMixPlannerMode::V2);
        assert_eq!(config.playback.automix_beatmatch.min_beats, 8);
        assert_eq!(config.playback.automix_beatmatch.preferred_beats, 16);
    }

    #[test]
    fn telemetry_can_be_explicitly_disabled() {
        let config = load_from(&[
            ("DISCORD_TOKEN", "token"),
            ("WOTOHA_TELEMETRY_ENABLED", "false"),
        ])
        .unwrap();

        assert!(!config.telemetry_enabled);
    }

    #[test]
    fn rejects_invalid_telemetry_enabled_value() {
        let error = load_from(&[
            ("DISCORD_TOKEN", "token"),
            ("WOTOHA_TELEMETRY_ENABLED", "sometimes"),
        ])
        .unwrap_err();

        assert!(matches!(
            error,
            ConfigError::InvalidBool {
                name: "WOTOHA_TELEMETRY_ENABLED",
                value
            } if value == "sometimes"
        ));
    }

    #[test]
    fn production_loudness_default_matches_runtime_defaults() {
        let config = LoudnessConfig::production_default();

        assert!(!config.enabled);
        assert_eq!(config.target_lufs, -16.0);
        assert_eq!(config.max_boost_db, 6.0);
        assert_eq!(config.true_peak_ceiling_dbtp, -2.0);
    }

    #[test]
    fn loudness_normalization_can_be_explicitly_enabled() {
        let config = load_from(&[
            ("DISCORD_TOKEN", "token"),
            ("WOTOHA_LOUDNESS_NORMALIZATION_ENABLED", "true"),
        ])
        .unwrap();

        assert!(config.playback.loudness.enabled);
    }

    #[test]
    fn rejects_nested_log_file_name() {
        let error = load_from(&[
            ("DISCORD_TOKEN", "token"),
            ("WOTOHA_LOG_FILE", "logs/app.log"),
        ])
        .unwrap_err();

        assert!(matches!(error, ConfigError::InvalidLogFileName { .. }));
    }

    #[test]
    fn rejects_pending_limit_above_queue_limit() {
        let error = load_from(&[
            ("DISCORD_TOKEN", "token"),
            ("WOTOHA_MAX_QUEUE_LEN", "32"),
            ("WOTOHA_MAX_PENDING_ENQUEUES", "64"),
        ])
        .unwrap_err();

        assert!(matches!(error, ConfigError::InvalidRelation { .. }));
    }

    #[test]
    fn rejects_non_finite_volume() {
        let error =
            load_from(&[("DISCORD_TOKEN", "token"), ("WOTOHA_DEFAULT_VOLUME", "nan")]).unwrap_err();

        assert!(matches!(error, ConfigError::OutOfRange { .. }));
    }

    #[test]
    fn legacy_shadow_flag_is_only_a_fallback_for_planner_mode() {
        let config = load_from(&[
            ("DISCORD_TOKEN", "token"),
            ("WOTOHA_AUTOMIX_V2_SHADOW_ENABLED", "true"),
        ])
        .unwrap();
        assert_eq!(
            config.playback.automix_planner_mode,
            AutoMixPlannerMode::Shadow
        );

        let config = load_from(&[
            ("DISCORD_TOKEN", "token"),
            ("WOTOHA_AUTOMIX_V2_SHADOW_ENABLED", "true"),
            ("WOTOHA_AUTOMIX_PLANNER_MODE", "legacy"),
        ])
        .unwrap();
        assert_eq!(
            config.playback.automix_planner_mode,
            AutoMixPlannerMode::Legacy
        );
    }

    #[test]
    fn rejects_invalid_planner_mode_and_inverted_blend_bounds() {
        assert!(matches!(
            load_from(&[
                ("DISCORD_TOKEN", "token"),
                ("WOTOHA_AUTOMIX_PLANNER_MODE", "wat")
            ]),
            Err(ConfigError::InvalidPlannerMode { .. })
        ));
        assert!(matches!(
            load_from(&[
                ("DISCORD_TOKEN", "token"),
                ("WOTOHA_AUTOMIX_BEATMATCH_MIN_BEATS", "32"),
                ("WOTOHA_AUTOMIX_BEATMATCH_PREFERRED_BEATS", "16"),
            ]),
            Err(ConfigError::InvalidRelation { .. })
        ));
    }

    #[test]
    fn accepts_loudness_range_boundaries() {
        let minimums = load_from(&[
            ("DISCORD_TOKEN", "token"),
            ("WOTOHA_LOUDNESS_TARGET_LUFS", "-24"),
            ("WOTOHA_LOUDNESS_MAX_BOOST_DB", "0"),
            ("WOTOHA_LOUDNESS_TRUE_PEAK_CEILING_DBTP", "-6"),
        ])
        .unwrap();

        assert_eq!(minimums.playback.loudness.target_lufs, -24.0);
        assert_eq!(minimums.playback.loudness.max_boost_db, 0.0);
        assert_eq!(minimums.playback.loudness.true_peak_ceiling_dbtp, -6.0);

        let maximums = load_from(&[
            ("DISCORD_TOKEN", "token"),
            ("WOTOHA_LOUDNESS_TARGET_LUFS", "-8"),
            ("WOTOHA_LOUDNESS_MAX_BOOST_DB", "12"),
            ("WOTOHA_LOUDNESS_TRUE_PEAK_CEILING_DBTP", "0"),
        ])
        .unwrap();

        assert_eq!(maximums.playback.loudness.target_lufs, -8.0);
        assert_eq!(maximums.playback.loudness.max_boost_db, 12.0);
        assert_eq!(maximums.playback.loudness.true_peak_ceiling_dbtp, 0.0);
    }

    #[test]
    fn rejects_invalid_loudness_boolean() {
        let error = load_from(&[
            ("DISCORD_TOKEN", "token"),
            ("WOTOHA_LOUDNESS_NORMALIZATION_ENABLED", "sometimes"),
        ])
        .unwrap_err();

        assert!(matches!(
            error,
            ConfigError::InvalidBool {
                name: "WOTOHA_LOUDNESS_NORMALIZATION_ENABLED",
                ..
            }
        ));
    }

    #[test]
    fn rejects_empty_and_non_numeric_loudness_values() {
        let error = load_from(&[
            ("DISCORD_TOKEN", "token"),
            ("WOTOHA_LOUDNESS_TARGET_LUFS", " "),
        ])
        .unwrap_err();
        assert!(matches!(
            error,
            ConfigError::Empty {
                name: "WOTOHA_LOUDNESS_TARGET_LUFS"
            }
        ));

        let error = load_from(&[
            ("DISCORD_TOKEN", "token"),
            ("WOTOHA_LOUDNESS_MAX_BOOST_DB", "loud"),
        ])
        .unwrap_err();
        assert!(matches!(
            error,
            ConfigError::InvalidNumber {
                name: "WOTOHA_LOUDNESS_MAX_BOOST_DB",
                ..
            }
        ));
    }

    #[test]
    fn rejects_non_finite_loudness_values() {
        for (name, value) in [
            ("WOTOHA_LOUDNESS_TARGET_LUFS", "NaN"),
            ("WOTOHA_LOUDNESS_MAX_BOOST_DB", "inf"),
            ("WOTOHA_LOUDNESS_TRUE_PEAK_CEILING_DBTP", "-inf"),
        ] {
            let error = load_from(&[("DISCORD_TOKEN", "token"), (name, value)]).unwrap_err();
            assert!(matches!(error, ConfigError::OutOfRange { .. }));
        }
    }

    #[test]
    fn rejects_out_of_range_loudness_values() {
        for (name, value) in [
            ("WOTOHA_LOUDNESS_TARGET_LUFS", "-24.1"),
            ("WOTOHA_LOUDNESS_TARGET_LUFS", "-7.9"),
            ("WOTOHA_LOUDNESS_MAX_BOOST_DB", "-0.1"),
            ("WOTOHA_LOUDNESS_MAX_BOOST_DB", "12.1"),
            ("WOTOHA_LOUDNESS_TRUE_PEAK_CEILING_DBTP", "-6.1"),
            ("WOTOHA_LOUDNESS_TRUE_PEAK_CEILING_DBTP", "0.1"),
        ] {
            let error = load_from(&[("DISCORD_TOKEN", "token"), (name, value)]).unwrap_err();
            assert!(matches!(error, ConfigError::OutOfRange { .. }));
        }
    }

    #[test]
    fn rejects_queue_limits_above_runtime_range() {
        let error =
            load_from(&[("DISCORD_TOKEN", "token"), ("WOTOHA_MAX_QUEUE_LEN", "513")]).unwrap_err();

        assert!(matches!(error, ConfigError::OutOfRange { .. }));

        let error = load_from(&[
            ("DISCORD_TOKEN", "token"),
            ("WOTOHA_MAX_PENDING_ENQUEUES", "65"),
        ])
        .unwrap_err();

        assert!(matches!(error, ConfigError::OutOfRange { .. }));
    }
}
