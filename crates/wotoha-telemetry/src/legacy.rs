//! Conservative importer for the historical tracing/debug log formats.

use std::{
    collections::{HashMap, VecDeque},
    fs::File,
    io::{self, BufRead, BufReader},
    path::{Path, PathBuf},
    sync::OnceLock,
};

use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{ListenerRecord, PlaybackEvent, PlaybackRecord};

#[derive(Debug, thiserror::Error)]
pub enum LegacyImportError {
    #[error("failed to read legacy source {path}: {source}")]
    Io { path: PathBuf, source: io::Error },
}

#[derive(Clone, Debug)]
struct Start {
    at_ms: i64,
    guild: String,
    runtime_id: String,
    provider: String,
    key: String,
    title: Option<String>,
    artist: Option<String>,
}

#[derive(Clone, Debug)]
struct End {
    at_ms: i64,
    guild: String,
    runtime_id: String,
    reason: String,
}

#[derive(Clone, Debug)]
struct Request {
    at_ms: i64,
    guild: String,
    user: String,
    request_url: Option<String>,
    request_url_ambiguous: bool,
}

#[derive(Clone, Debug)]
struct Enqueue {
    at_ms: i64,
    guild: String,
    key: String,
    user: Option<String>,
    request_url: Option<String>,
    title: Option<String>,
    artist: Option<String>,
}

#[derive(Default)]
struct Parsed {
    starts: Vec<Start>,
    ends: Vec<End>,
    requests: Vec<Request>,
    enqueues: Vec<Enqueue>,
}

/// Parses one runtime log or `journalctl -o json` file.
pub fn parse_legacy_file(path: impl AsRef<Path>) -> Result<Vec<PlaybackEvent>, LegacyImportError> {
    let path = path.as_ref();
    let file = File::open(path).map_err(|source| LegacyImportError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut parsed = Parsed::default();
    for line in BufReader::new(file).lines() {
        let line = line.map_err(|source| LegacyImportError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let (at_ms, message) = parse_timestamped_line(&line);
        let Some(at_ms) = at_ms else { continue };
        parse_message(&message, at_ms, &mut parsed);
    }
    Ok(build_events(parsed))
}

/// Imports several sources together so command lines can be matched across rotations.
pub fn parse_legacy_files(paths: &[PathBuf]) -> Result<Vec<PlaybackEvent>, LegacyImportError> {
    let mut parsed = Parsed::default();
    for path in paths {
        let file = File::open(path).map_err(|source| LegacyImportError::Io {
            path: path.clone(),
            source,
        })?;
        for line in BufReader::new(file).lines() {
            let line = line.map_err(|source| LegacyImportError::Io {
                path: path.clone(),
                source,
            })?;
            let (at_ms, message) = parse_timestamped_line(&line);
            let Some(at_ms) = at_ms else { continue };
            parse_message(&message, at_ms, &mut parsed);
        }
    }
    Ok(build_events(parsed))
}

pub fn deterministic_source_id(events: &[PlaybackEvent]) -> String {
    let serialized = serde_json::to_vec(events).unwrap_or_default();
    let digest = Sha256::digest(serialized);
    format!("legacy:{}", hex(&digest))
}

fn parse_timestamped_line(line: &str) -> (Option<i64>, String) {
    if let Ok(value) = serde_json::from_str::<Value>(line) {
        let timestamp = value
            .get("__REALTIME_TIMESTAMP")
            .and_then(Value::as_str)
            .and_then(|micros| micros.parse::<i64>().ok())
            .map(|micros| micros / 1000);
        let message = value
            .get("MESSAGE")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_default();
        return (timestamp, message);
    }

    static TIMESTAMP_RE: OnceLock<Regex> = OnceLock::new();
    let timestamp_re = TIMESTAMP_RE.get_or_init(|| {
        Regex::new(r"^(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z)\s+").unwrap()
    });
    if let Some(captures) = timestamp_re.captures(line) {
        let stamp = captures
            .get(1)
            .map(|capture| capture.as_str())
            .unwrap_or_default();
        let rest = captures
            .get(0)
            .map_or(line, |capture| &line[capture.end()..]);
        return (parse_rfc3339_utc_ms(stamp), rest.to_owned());
    }
    (None, String::new())
}

fn parse_message(message: &str, at_ms: i64, parsed: &mut Parsed) {
    let guild = capture_token(message, "guild_id");
    if message.contains("/play received") || message.contains("received play command") {
        if let (Some(guild), Some(user)) = (guild.clone(), capture_token(message, "user_id")) {
            let request_url = capture_request_url(message);
            if let Some(request) = parsed.requests.iter_mut().find(|request| {
                request.guild == guild
                    && request.user == user
                    && (request.at_ms - at_ms).abs() <= 1_000
            }) {
                if !request.request_url_ambiguous {
                    match (request.request_url.as_deref(), request_url.as_deref()) {
                        (Some(existing), Some(incoming)) if existing != incoming => {
                            request.request_url = None;
                            request.request_url_ambiguous = true;
                        }
                        (None, Some(incoming)) => {
                            request.request_url = Some(incoming.to_owned());
                        }
                        _ => {}
                    }
                }
            } else {
                parsed.requests.push(Request {
                    at_ms,
                    guild,
                    user,
                    request_url,
                    request_url_ambiguous: false,
                });
            }
        }
    }

    if message.contains("control.play ok") {
        if let (Some(key), Some(_provider)) = (
            capture_token(message, "key").or_else(|| capture_token(message, "canonical_key")),
            capture_token(message, "provider").or_else(|| capture_token(message, "provider_id")),
        ) {
            let mut candidates = parsed
                .requests
                .iter()
                .enumerate()
                .filter(|(_, request)| {
                    (at_ms - request.at_ms).abs() <= 30_000
                        && guild.as_ref().is_none_or(|guild| guild == &request.guild)
                })
                .map(|(index, request)| (index, (at_ms - request.at_ms).abs()))
                .collect::<Vec<_>>();
            candidates.sort_by_key(|(_, distance)| *distance);
            let paired_user = candidates.first().and_then(|(index, distance)| {
                let clearly_nearest = candidates.get(1).is_none_or(|(_, next_distance)| {
                    next_distance.saturating_sub(*distance) >= 1_000
                });
                (*distance <= 10_000 && (candidates.len() == 1 || clearly_nearest))
                    .then_some(*index)
            });
            let paired = paired_user.map(|index| parsed.requests.remove(index));
            let request_url = paired.as_ref().and_then(|request| {
                (!request.request_url_ambiguous)
                    .then(|| request.request_url.clone())
                    .flatten()
            });
            let success_guild = guild
                .clone()
                .or_else(|| paired.as_ref().map(|request| request.guild.clone()));
            if let Some(guild) = success_guild {
                parsed.enqueues.push(Enqueue {
                    at_ms,
                    guild,
                    key,
                    user: paired.map(|request| request.user),
                    request_url,
                    title: capture_value(message, "title"),
                    artist: capture_value(message, "artist"),
                });
            }
        }
    }

    if message.contains("runtime accepted track")
        || message.contains("voice: runtime.play_track ok")
        || message.contains("runtime: play_track start")
    {
        if let (Some(guild), Some(runtime_id), Some(provider), Some(key)) = (
            guild.clone(),
            capture_token(message, "playback_id"),
            capture_token(message, "provider_id").or_else(|| capture_token(message, "provider")),
            capture_token(message, "canonical_key").or_else(|| capture_token(message, "key")),
        ) {
            parsed.starts.push(Start {
                at_ms,
                guild,
                runtime_id,
                provider,
                key,
                title: capture_value(message, "title"),
                artist: capture_value(message, "artist"),
            });
        }
    }

    if message.contains("runtime reported track end") || message.contains("runtime: track end") {
        if let (Some(guild), Some(runtime_id)) = (guild, capture_token(message, "playback_id")) {
            let reason = if message.contains("reason=Completed") {
                "completed"
            } else if message.contains("reason=Stopped") {
                "stopped"
            } else {
                "unknown"
            };
            parsed.ends.push(End {
                at_ms,
                guild,
                runtime_id,
                reason: reason.to_owned(),
            });
        }
    }
}

fn capture_token(message: &str, name: &str) -> Option<String> {
    let marker = format!("{name}=");
    let start = message.find(&marker)? + marker.len();
    let value = &message[start..];
    let value = if let Some(rest) = value.strip_prefix('"') {
        let end = rest.find('"')?;
        &rest[..end]
    } else {
        value.split_whitespace().next().unwrap_or_default()
    };
    (!value.is_empty()).then(|| value.to_owned())
}

fn capture_value(message: &str, name: &str) -> Option<String> {
    let marker = format!("{name}=");
    let start = message.find(&marker)? + marker.len();
    let value = &message[start..];
    let value = if value.starts_with('"') {
        let end = value[1..].find('"')? + 1;
        value.get(1..end)?.to_owned()
    } else {
        value
            .split(" now_playing=")
            .next()
            .unwrap_or(value)
            .split(" paused=")
            .next()
            .unwrap_or(value)
            .split(" artist=")
            .next()
            .unwrap_or(value)
            .to_owned()
    };
    let value = value.trim().trim_end_matches('"').to_owned();
    (!value.is_empty() && value != "<unknown>").then_some(value)
}

fn capture_request_url(message: &str) -> Option<String> {
    let marker = "url=";
    let (start, _) = message.match_indices(marker).find(|(start, _)| {
        *start == 0
            || message[..*start]
                .chars()
                .next_back()
                .is_some_and(char::is_whitespace)
    })?;
    let value = message[start + marker.len()..].trim_start();
    let raw_url = if let Some(quoted) = value.strip_prefix('"') {
        quoted.split_once('"')?.0
    } else {
        value.split_whitespace().next()?
    };
    let normalized = raw_url.to_ascii_lowercase();
    if ["redacted", "hidden", "<invalid-url>", "...", "…"]
        .iter()
        .any(|marker| normalized.contains(marker))
    {
        return None;
    }

    crate::normalize_page_url(raw_url)
}

fn build_events(mut parsed: Parsed) -> Vec<PlaybackEvent> {
    parsed.starts.sort_by_key(|start| start.at_ms);
    parsed.ends.sort_by_key(|end| end.at_ms);
    parsed.enqueues.sort_by_key(|enqueue| enqueue.at_ms);

    // Runtime IDs reset when the process restarts, while both debug and tracing
    // emit the same accepted playback. Collapse only near-identical duplicates.
    let mut starts: Vec<Start> = Vec::new();
    for start in parsed.starts {
        if let Some(existing) = starts.iter_mut().rev().find(|existing| {
            existing.guild == start.guild
                && existing.runtime_id == start.runtime_id
                && existing.key == start.key
                && (existing.at_ms - start.at_ms).abs() <= 1_000
        }) {
            existing.at_ms = existing.at_ms.min(start.at_ms);
            existing.title = existing.title.clone().or(start.title);
            existing.artist = existing.artist.clone().or(start.artist);
        } else {
            starts.push(start);
        }
    }
    starts.sort_by_key(|start| start.at_ms);

    let mut queues: HashMap<(String, String), VecDeque<Enqueue>> = HashMap::new();
    for enqueue in parsed.enqueues {
        queues
            .entry((enqueue.guild.clone(), enqueue.key.clone()))
            .or_default()
            .push_back(enqueue);
    }

    let mut events = Vec::with_capacity(starts.len());
    let mut previous_end_by_guild: HashMap<String, (String, String, i64)> = HashMap::new();
    let mut previous_requester_by_guild_key: HashMap<(String, String), Option<String>> =
        HashMap::new();
    for (index, start) in starts.iter().enumerate() {
        let next_start_at = starts[index + 1..]
            .iter()
            .find(|next| next.guild == start.guild)
            .map(|next| next.at_ms);
        let end = parsed.ends.iter().find(|end| {
            end.guild == start.guild
                && end.runtime_id == start.runtime_id
                && end.at_ms >= start.at_ms
                && next_start_at.is_none_or(|next| end.at_ms <= next)
        });
        let (ended_at_ms, end_reason) = match end {
            Some(end) => (end.at_ms.max(start.at_ms), end.reason.as_str()),
            None if next_start_at.is_some() => {
                (next_start_at.unwrap().max(start.at_ms), "replaced")
            }
            None => (start.at_ms, "interrupted"),
        };
        let queue = queues
            .entry((start.guild.clone(), start.key.clone()))
            .or_default();
        let enqueue = queue
            .front()
            .filter(|enqueue| enqueue.at_ms <= start.at_ms.saturating_add(5_000))
            .cloned();
        let enqueue = enqueue.and_then(|_| queue.pop_front());
        let repeated = previous_end_by_guild.get(&start.guild).is_some_and(
            |(previous_key, previous_reason, previous_end_ms)| {
                previous_key == &start.key
                    && previous_reason == "completed"
                    && start.at_ms.saturating_sub(*previous_end_ms) <= 10_000
            },
        ) && enqueue.is_none();
        let enqueue_type = if enqueue.is_some() {
            "manual"
        } else if repeated {
            "loop_heuristic"
        } else {
            "legacy_unknown"
        };
        let request_key = (start.guild.clone(), start.key.clone());
        let requested_by = if let Some(enqueue) = enqueue.as_ref() {
            previous_requester_by_guild_key.insert(request_key.clone(), enqueue.user.clone());
            enqueue.user.clone()
        } else if repeated {
            previous_requester_by_guild_key
                .get(&request_key)
                .cloned()
                .flatten()
        } else {
            None
        };
        let request_url = enqueue
            .as_ref()
            .filter(|_| requested_by.is_some())
            .and_then(|entry| entry.request_url.as_deref())
            .and_then(crate::normalize_page_url);
        previous_end_by_guild.insert(
            start.guild.clone(),
            (start.key.clone(), end_reason.to_owned(), ended_at_ms),
        );
        let (title, artist) = enqueue
            .as_ref()
            .map(|entry| {
                (
                    start.title.clone().or(entry.title.clone()),
                    start.artist.clone().or(entry.artist.clone()),
                )
            })
            .unwrap_or_else(|| (start.title.clone(), start.artist.clone()));
        let playback_id = legacy_playback_id(start);
        events.push(PlaybackEvent::new(
            PlaybackRecord {
                playback_id,
                guild_id: start.guild.clone(),
                source: start.provider.clone(),
                source_id: source_id_from_key(&start.key),
                request_source: None,
                request_source_id: None,
                request_url,
                source_url: None,
                title,
                artist,
                artwork_url: None,
                duration_ms: None,
                isrc: None,
                requested_by,
                started_at_ms: start.at_ms,
                ended_at_ms,
                played_ms: ended_at_ms.saturating_sub(start.at_ms),
                end_reason: end_reason.to_owned(),
                enqueue_type: enqueue_type.to_owned(),
                played_ms_quality: "legacy_estimate".to_owned(),
            },
            Vec::<ListenerRecord>::new(),
        ));
    }
    events
}

fn source_id_from_key(key: &str) -> Option<String> {
    key.rsplit_once(':')
        .map(|(_, id)| id.to_owned())
        .filter(|id| !id.is_empty())
}

fn legacy_playback_id(start: &Start) -> String {
    let input = format!(
        "{}\0{}\0{}\0{}",
        start.guild, start.runtime_id, start.at_ms, start.key
    );
    let digest = Sha256::digest(input.as_bytes());
    format!("legacy:{}", hex(&digest))
}

fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

fn parse_rfc3339_utc_ms(value: &str) -> Option<i64> {
    let date_time = value.strip_suffix('Z')?;
    let (date, time) = date_time.split_once('T')?;
    let mut date_parts = date.split('-').map(|part| part.parse::<i64>().ok());
    let year = date_parts.next()??;
    let month = date_parts.next()??;
    let day = date_parts.next()??;
    let (whole_seconds, fraction) = time.split_once('.').unwrap_or((time, ""));
    let mut time_parts = whole_seconds
        .split(':')
        .map(|part| part.parse::<i64>().ok());
    let hour = time_parts.next()??;
    let minute = time_parts.next()??;
    let second = time_parts.next()??;
    let days = days_from_civil(year, month, day);
    let whole_ms = (days * 86_400 + hour * 3_600 + minute * 60 + second) * 1_000;
    let fractional_ms = if fraction.is_empty() {
        0
    } else {
        let padded = format!("{fraction:0<3}");
        padded.get(..3)?.parse::<i64>().ok()?
    };
    Some(whole_ms + fractional_ms)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let adjusted_month = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * adjusted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::{capture_request_url, parse_legacy_file, parse_rfc3339_utc_ms};
    use std::{
        fs,
        time::{SystemTime, UNIX_EPOCH},
    };

    #[test]
    fn parses_runtime_markers_and_matches_requester_conservatively() {
        let dir = std::env::temp_dir().join(format!(
            "legacy-{}.log",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::write(&dir, concat!(
            "2026-10-01T11:34:28.000000Z INFO wotoha_debug: discord: /play received guild_id=1 user_id=42 url=https://youtu.be/[redacted]\n",
            "2026-10-01T11:34:29.000000Z INFO wotoha_debug: discord: control.play ok provider=youtube key=youtube:video:abc title=Song artist=Artist now_playing=true\n",
            "2026-10-01T11:34:32.112965Z INFO wotoha_debug: voice: runtime.play_track ok guild_id=1 session_id=2 playback_id=3 provider=youtube key=youtube:video:abc title=Song\n",
            "2026-10-01T11:37:30.513528Z INFO wotoha_voice::playback: runtime reported track end guild_id=1 session_id=2 playback_id=3 reason=Completed\n"
        )).unwrap();
        let events = parse_legacy_file(&dir).unwrap();
        fs::remove_file(dir).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].playback.requested_by.as_deref(), Some("42"));
        assert_eq!(events[0].playback.request_url, None);
        assert_eq!(events[0].playback.end_reason, "completed");
        assert_eq!(events[0].playback.played_ms, 178_401);
    }

    #[test]
    fn parses_docker_timestamped_request_url_and_normalizes_trackers() {
        let dir = std::env::temp_dir().join(format!(
            "legacy-docker-{}.log",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::write(
            &dir,
            concat!(
                "2026-12-09T11:34:28.000000001Z 2026-12-09T11:34:28.000Z INFO wotoha_debug: discord: /play received guild_id=1 user_id=42 url=https://open.spotify.com/track/example-track?si=share&utm_campaign=copy\n",
                "2026-12-09T11:34:29.000000001Z 2026-12-09T11:34:29.000Z INFO wotoha_debug: discord: control.play ok guild_id=1 provider=youtube key=youtube:video:abc title=Song artist=Artist now_playing=true\n",
                "2026-12-09T11:34:32.112965001Z 2026-12-09T11:34:32.112Z INFO wotoha_debug: voice: runtime.play_track ok guild_id=1 session_id=2 playback_id=3 provider=youtube key=youtube:video:abc title=Song\n",
                "2026-12-09T11:37:30.513528001Z 2026-12-09T11:37:30.513Z INFO wotoha_voice::playback: runtime reported track end guild_id=1 session_id=2 playback_id=3 reason=Completed\n"
            ),
        )
        .unwrap();
        let events = parse_legacy_file(&dir).unwrap();
        fs::remove_file(dir).unwrap();

        assert_eq!(events.len(), 1);
        assert_eq!(events[0].playback.requested_by.as_deref(), Some("42"));
        assert_eq!(
            events[0].playback.request_url.as_deref(),
            Some("https://open.spotify.com/track/example-track")
        );
    }

    #[test]
    fn request_url_capture_rejects_redacted_stream_and_insecure_urls() {
        for message in [
            "discord: /play received guild_id=1 user_id=42 url=https://youtu.be/[redacted]",
            "discord: /play received guild_id=1 user_id=42 url=https://rr1.googlevideo.com/videoplayback?token=private",
            "discord: /play received guild_id=1 user_id=42 url=http://youtu.be/example",
        ] {
            assert_eq!(capture_request_url(message), None);
        }
        assert_eq!(
            capture_request_url(
                "discord: /play received guild_id=1 user_id=42 url=https://open.spotify.com/track/example?access_token=private"
            )
            .as_deref(),
            Some("https://open.spotify.com/track/example")
        );
    }

    #[test]
    fn ambiguous_requester_match_does_not_attach_a_request_url() {
        let dir = std::env::temp_dir().join(format!(
            "legacy-ambiguous-{}.log",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::write(
            &dir,
            concat!(
                "2026-10-01T11:34:28.000000Z INFO wotoha_debug: discord: /play received guild_id=1 user_id=42 url=https://open.spotify.com/track/first\n",
                "2026-10-01T11:34:28.100000Z INFO wotoha_debug: discord: /play received guild_id=1 user_id=43 url=https://open.spotify.com/track/second\n",
                "2026-10-01T11:34:28.050000Z INFO wotoha_debug: discord: control.play ok guild_id=1 provider=youtube key=youtube:video:abc title=Song artist=Artist now_playing=true\n",
                "2026-10-01T11:34:32.112965Z INFO wotoha_debug: voice: runtime.play_track ok guild_id=1 session_id=2 playback_id=3 provider=youtube key=youtube:video:abc title=Song\n",
                "2026-10-01T11:37:30.513528Z INFO wotoha_voice::playback: runtime reported track end guild_id=1 session_id=2 playback_id=3 reason=Completed\n"
            ),
        )
        .unwrap();
        let events = parse_legacy_file(&dir).unwrap();
        fs::remove_file(dir).unwrap();

        assert_eq!(events.len(), 1);
        assert_eq!(events[0].playback.requested_by, None);
        assert_eq!(events[0].playback.request_url, None);
    }

    #[test]
    fn parses_microsecond_utc_timestamp() {
        assert_eq!(
            parse_rfc3339_utc_ms("1970-01-01T00:00:01.123456Z"),
            Some(1_123)
        );
    }
}
