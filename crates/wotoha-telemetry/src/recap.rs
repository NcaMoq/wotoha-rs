use std::{path::Path, time::SystemTime};

use rusqlite::{Connection, params};
use serde_json::{Value, json};

use crate::{SCHEMA_VERSION, StoreError};

const RANKING_LIMIT: i64 = 10;
const TOP_LISTENERS_LIMIT: i64 = 3;
const TOP_REQUESTERS_LIMIT: i64 = 3;

pub fn generate_guild_recap(
    database_path: impl AsRef<Path>,
    guild_id: &str,
    year: i32,
) -> Result<Value, StoreError> {
    validate_ids(guild_id, None, year)?;
    let (start, full_end) = period_bounds(year);
    let generated = unix_ms();
    let current_year = utc_year(generated);
    let end = if year == current_year {
        generated
    } else {
        full_end
    };
    let is_final = year < current_year;
    let connection = crate::store::open_database(database_path.as_ref())?;
    let (play_count, total_played_ms, data_available_from_ms, unique_tracks, request_count, loop_measured, loop_estimated, listeners): (i64, i64, Option<i64>, i64, i64, i64, i64, i64) = connection.query_row(
        "SELECT COUNT(*), COALESCE(SUM(played_ms), 0), MIN(started_at_ms), COUNT(DISTINCT \
           CASE WHEN isrc IS NOT NULL AND isrc != '' THEN 'isrc:' || UPPER(isrc) \
                WHEN source_id IS NOT NULL AND source_id != '' THEN source || ':' || source_id \
                ELSE 'playback:' || playback_id END), \
           COALESCE(SUM(CASE WHEN requested_by IS NOT NULL THEN 1 ELSE 0 END), 0), \
           COALESCE(SUM(CASE WHEN enqueue_type='loop' THEN 1 ELSE 0 END), 0), \
           COALESCE(SUM(CASE WHEN enqueue_type='loop_heuristic' THEN 1 ELSE 0 END), 0), \
           (SELECT COUNT(DISTINCT l.user_id) FROM listening_history l JOIN playback_history p USING(playback_id) \
             WHERE p.guild_id=?1 AND p.started_at_ms>=?2 AND p.started_at_ms<?3) \
         FROM playback_history WHERE guild_id=?1 AND started_at_ms>=?2 AND started_at_ms<?3",
        params![guild_id, start, end],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?, row.get(7)?)),
    )?;

    let monthly = query_json_rows(
        &connection,
        "SELECT strftime('%Y-%m', started_at_ms / 1000, 'unixepoch') AS month, COUNT(*) AS playback_count, COALESCE(SUM(played_ms),0) AS played_ms \
         FROM playback_history WHERE guild_id=?1 AND started_at_ms>=?2 AND started_at_ms<?3 \
         GROUP BY month ORDER BY month",
        guild_id,
        start,
        end,
        |row| {
            Ok(
                json!({"month": row.get::<_, Option<String>>(0)?, "playback_count": row.get::<_, i64>(1)?, "played_ms": row.get::<_, i64>(2)?}),
            )
        },
        None,
    )?;
    let sources = query_json_rows(
        &connection,
        "SELECT source, COUNT(*) AS playback_count, COALESCE(SUM(played_ms),0) AS played_ms FROM playback_history \
         WHERE guild_id=?1 AND started_at_ms>=?2 AND started_at_ms<?3 GROUP BY source ORDER BY playback_count DESC, source",
        guild_id,
        start,
        end,
        |row| {
            Ok(
                json!({"source": row.get::<_, String>(0)?, "playback_count": row.get::<_, i64>(1)?, "played_ms": row.get::<_, i64>(2)?}),
            )
        },
        None,
    )?;
    let top_tracks = query_json_rows(
        &connection,
        "SELECT MAX(title), MAX(artist), MAX(artwork_url), \
           CASE WHEN COUNT(DISTINCT source_url)=1 THEN MAX(source_url) ELSE NULL END, \
           MAX(source), MAX(source_id), MAX(isrc), \
           COUNT(*), COALESCE(SUM(played_ms),0), \
           COALESCE(SUM(CASE WHEN enqueue_type IN ('loop','loop_heuristic') THEN 1 ELSE 0 END), 0), \
           CASE WHEN SUM(CASE WHEN enqueue_type='loop' THEN 1 ELSE 0 END)>0 THEN 'measured' \
                WHEN SUM(CASE WHEN enqueue_type='loop_heuristic' THEN 1 ELSE 0 END)>0 THEN 'estimated' ELSE 'none' END \
         FROM playback_history WHERE guild_id=?1 AND started_at_ms>=?2 AND started_at_ms<?3 \
         GROUP BY CASE WHEN isrc IS NOT NULL AND isrc != '' THEN 'isrc:' || UPPER(isrc) \
                       WHEN source_id IS NOT NULL AND source_id != '' THEN source || ':' || source_id \
                       ELSE 'playback:' || playback_id END \
         ORDER BY COUNT(*) DESC, SUM(played_ms) DESC LIMIT ?4",
        guild_id,
        start,
        end,
        |row| {
            Ok(json!({
                "title": row.get::<_, Option<String>>(0)?, "artist": row.get::<_, Option<String>>(1)?,
                "artwork_url": row.get::<_, Option<String>>(2)?, "source_url": row.get::<_, Option<String>>(3)?,
                "source": row.get::<_, Option<String>>(4)?, "source_id": row.get::<_, Option<String>>(5)?, "isrc": row.get::<_, Option<String>>(6)?,
                "playback_count": row.get::<_, i64>(7)?, "played_ms": row.get::<_, i64>(8)?,
                "loop_count": row.get::<_, i64>(9)?, "loop_count_quality": row.get::<_, String>(10)?
            }))
        },
        Some(RANKING_LIMIT),
    )?;
    let top_artists = query_json_rows(
        &connection,
        "SELECT artist, COUNT(*) AS playback_count, COALESCE(SUM(played_ms),0) AS played_ms FROM playback_history \
         WHERE guild_id=?1 AND started_at_ms>=?2 AND started_at_ms<?3 AND artist IS NOT NULL AND artist != '' \
         GROUP BY artist COLLATE NOCASE ORDER BY playback_count DESC, played_ms DESC LIMIT ?4",
        guild_id,
        start,
        end,
        |row| {
            Ok(
                json!({"artist": row.get::<_, String>(0)?, "playback_count": row.get::<_, i64>(1)?, "played_ms": row.get::<_, i64>(2)?}),
            )
        },
        Some(RANKING_LIMIT),
    )?;
    let top_listeners = query_json_rows(
        &connection,
        "SELECT l.user_id, COALESCE(SUM(l.listened_ms), 0) AS listened_ms, \
           COUNT(DISTINCT p.playback_id) AS play_count, \
           COUNT(DISTINCT CASE WHEN p.enqueue_type IN ('loop','loop_heuristic') THEN p.playback_id END) AS repeat_play_count, \
           COUNT(DISTINCT CASE WHEN p.enqueue_type='loop' THEN p.playback_id END) AS measured_repeat_play_count, \
           COUNT(DISTINCT CASE WHEN p.enqueue_type='loop_heuristic' THEN p.playback_id END) AS estimated_repeat_play_count \
         FROM listening_history l JOIN playback_history p USING(playback_id) \
         WHERE p.guild_id=?1 AND p.started_at_ms>=?2 AND p.started_at_ms<?3 AND l.listened_ms>0 \
         GROUP BY l.user_id \
         ORDER BY SUM(l.listened_ms) DESC, repeat_play_count DESC, play_count DESC, l.user_id ASC LIMIT ?4",
        guild_id,
        start,
        end,
        |row| {
            Ok(json!({
                "user_id": row.get::<_, String>(0)?,
                "listened_ms": row.get::<_, i64>(1)?,
                "play_count": row.get::<_, i64>(2)?,
                "repeat_play_count": row.get::<_, i64>(3)?,
                "measured_repeat_play_count": row.get::<_, i64>(4)?,
                "estimated_repeat_play_count": row.get::<_, i64>(5)?
            }))
        },
        Some(TOP_LISTENERS_LIMIT),
    )?;
    let requester_count: i64 = connection.query_row(
        "SELECT COUNT(DISTINCT requested_by) FROM playback_history WHERE guild_id=?1 AND started_at_ms>=?2 AND started_at_ms<?3",
        params![guild_id, start, end], |row| row.get(0),
    )?;
    let top_requesters = query_json_rows(
        &connection,
        "SELECT requested_by, \
           SUM(CASE WHEN enqueue_type NOT IN ('loop', 'loop_heuristic') THEN 1 ELSE 0 END) AS request_count, \
           COUNT(*) AS play_count, \
           SUM(CASE WHEN enqueue_type IN ('loop', 'loop_heuristic') THEN 1 ELSE 0 END) AS loop_play_count, \
           SUM(CASE WHEN enqueue_type='loop' THEN 1 ELSE 0 END) AS measured_loop_play_count, \
           SUM(CASE WHEN enqueue_type='loop_heuristic' THEN 1 ELSE 0 END) AS estimated_loop_play_count, \
           COUNT(DISTINCT \
           CASE WHEN isrc IS NOT NULL AND isrc != '' THEN 'isrc:' || UPPER(isrc) \
                WHEN source_id IS NOT NULL AND source_id != '' THEN source || ':' || source_id \
                ELSE 'playback:' || playback_id END) AS unique_track_count \
         FROM playback_history WHERE guild_id=?1 AND started_at_ms>=?2 AND started_at_ms<?3 \
           AND requested_by IS NOT NULL AND requested_by != '' \
         GROUP BY requested_by ORDER BY play_count DESC, request_count DESC, requested_by ASC LIMIT ?4",
        guild_id,
        start,
        end,
        |row| {
            Ok(json!({
                "user_id": row.get::<_, String>(0)?,
                "request_count": row.get::<_, i64>(1)?,
                "play_count": row.get::<_, i64>(2)?,
                "loop_play_count": row.get::<_, i64>(3)?,
                "measured_loop_play_count": row.get::<_, i64>(4)?,
                "estimated_loop_play_count": row.get::<_, i64>(5)?,
                "unique_track_count": row.get::<_, i64>(6)?
            }))
        },
        Some(TOP_REQUESTERS_LIMIT),
    )?;
    let (listener_rows, listening_available_from): (i64, Option<i64>) = connection.query_row(
        "SELECT COUNT(*), MIN(p.started_at_ms) FROM listening_history l JOIN playback_history p USING(playback_id) \
         WHERE p.guild_id=?1 AND p.started_at_ms>=?2 AND p.started_at_ms<?3",
        params![guild_id, start, end], |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let quality = query_json_rows(
        &connection,
        "SELECT played_ms_quality, COUNT(*) FROM playback_history WHERE guild_id=?1 AND started_at_ms>=?2 AND started_at_ms<?3 GROUP BY played_ms_quality ORDER BY played_ms_quality",
        guild_id,
        start,
        end,
        |row| {
            Ok(
                json!({"quality": row.get::<_, String>(0)?, "playback_count": row.get::<_, i64>(1)?}),
            )
        },
        None,
    )?;

    Ok(json!({
        "schema_version": SCHEMA_VERSION,
        "algorithm_version": "v1.3.0",
        "guild_id": guild_id,
        "year": year,
        "generated_at_ms": generated,
        "period_start_ms": start,
        "period_end_ms": end,
        "data_available_from_ms": data_available_from_ms,
        "is_final": is_final,
        "summary": {
            "playback_count": play_count,
            "total_played_ms": total_played_ms,
            "unique_track_count": unique_tracks,
            "top_tracks": top_tracks,
            "top_artists": top_artists,
            "top_listeners": top_listeners,
            "monthly": monthly,
            "sources": sources,
            "request_count": request_count,
            "unique_requesters": requester_count,
            "top_requesters": top_requesters,
            "loop_replays": {"measured": loop_measured, "estimated": loop_estimated},
            "active_listener_count": listeners,
            "listening_coverage": {
                "available": listener_rows > 0,
                "record_count": listener_rows,
                "available_from_ms": listening_available_from,
                "missing_data_is_zero": false
            },
            "played_ms_quality": quality,
            "measurement_limitations": [
                "runtime_active_monotonic is an approximation; pause, seek and buffering gaps are not measured exactly",
                "records crossing a UTC month or year boundary are attributed by started_at_ms and are not split",
                "tracks without ISRC are grouped only by exact source and source_id; rows without source_id remain separate"
            ]
        }
    }))
}

pub fn generate_user_recap(
    database_path: impl AsRef<Path>,
    guild_id: &str,
    user_id: &str,
    year: i32,
) -> Result<Value, StoreError> {
    validate_ids(guild_id, Some(user_id), year)?;
    let (start, full_end) = period_bounds(year);
    let generated = unix_ms();
    let current_year = utc_year(generated);
    let end = if year == current_year {
        generated
    } else {
        full_end
    };
    let is_final = year < current_year;
    let connection = crate::store::open_database(database_path.as_ref())?;
    let (requested_count, request_ms, request_data_from): (i64, i64, Option<i64>) = connection
        .query_row(
            "SELECT COUNT(*), COALESCE(SUM(played_ms),0), MIN(started_at_ms) FROM playback_history \
         WHERE guild_id=?1 AND requested_by=?2 AND started_at_ms>=?3 AND started_at_ms<?4",
            params![guild_id, user_id, start, end],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
    let (listening_count, listened_ms, listening_data_from, unique_tracks): (i64, i64, Option<i64>, i64) = connection.query_row(
        "SELECT COUNT(*), COALESCE(SUM(l.listened_ms),0), MIN(p.started_at_ms), COUNT(DISTINCT \
           CASE WHEN p.isrc IS NOT NULL AND p.isrc != '' THEN 'isrc:' || UPPER(p.isrc) \
                WHEN p.source_id IS NOT NULL AND p.source_id != '' THEN p.source || ':' || p.source_id \
                ELSE 'playback:' || p.playback_id END) \
         FROM listening_history l JOIN playback_history p USING(playback_id) \
         WHERE p.guild_id=?1 AND l.user_id=?2 AND p.started_at_ms>=?3 AND p.started_at_ms<?4",
        params![guild_id, user_id, start, end], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    let top_listened_tracks = query_user_rows(
        &connection,
        "SELECT MAX(p.title), MAX(p.artist), MAX(p.artwork_url), \
           CASE WHEN COUNT(DISTINCT p.source_url)=1 THEN MAX(p.source_url) ELSE NULL END, \
           MAX(p.source), MAX(p.source_id), MAX(p.isrc), \
           COUNT(DISTINCT p.playback_id), SUM(l.listened_ms) \
         FROM listening_history l JOIN playback_history p USING(playback_id) \
         WHERE p.guild_id=?1 AND l.user_id=?2 AND p.started_at_ms>=?3 AND p.started_at_ms<?4 \
         GROUP BY CASE WHEN p.isrc IS NOT NULL AND p.isrc != '' THEN 'isrc:' || UPPER(p.isrc) \
                       WHEN p.source_id IS NOT NULL AND p.source_id != '' THEN p.source || ':' || p.source_id \
                       ELSE 'playback:' || p.playback_id END ORDER BY COUNT(*) DESC, SUM(l.listened_ms) DESC LIMIT ?5",
        UserQueryScope {
            guild_id,
            user_id,
            start_ms: start,
            end_ms: end,
        },
        |row| {
            Ok(
                json!({"title": row.get::<_, Option<String>>(0)?, "artist": row.get::<_, Option<String>>(1)?, "artwork_url": row.get::<_, Option<String>>(2)?, "source_url": row.get::<_, Option<String>>(3)?, "source": row.get::<_, Option<String>>(4)?, "source_id": row.get::<_, Option<String>>(5)?, "isrc": row.get::<_, Option<String>>(6)?, "playback_count": row.get::<_, i64>(7)?, "listened_ms": row.get::<_, i64>(8)?}),
            )
        },
        Some(RANKING_LIMIT),
    )?;
    let top_listened_artists = query_user_rows(
        &connection,
        "SELECT p.artist, COUNT(DISTINCT p.playback_id), SUM(l.listened_ms) FROM listening_history l \
         JOIN playback_history p USING(playback_id) WHERE p.guild_id=?1 AND l.user_id=?2 \
         AND p.started_at_ms>=?3 AND p.started_at_ms<?4 AND p.artist IS NOT NULL AND p.artist != '' \
         GROUP BY p.artist COLLATE NOCASE ORDER BY COUNT(*) DESC, SUM(l.listened_ms) DESC LIMIT ?5",
        UserQueryScope {
            guild_id,
            user_id,
            start_ms: start,
            end_ms: end,
        },
        |row| {
            Ok(
                json!({"artist": row.get::<_, String>(0)?, "playback_count": row.get::<_, i64>(1)?, "listened_ms": row.get::<_, i64>(2)?}),
            )
        },
        Some(RANKING_LIMIT),
    )?;
    let top_requested_tracks = query_user_rows(
        &connection,
        "SELECT MAX(title), MAX(artist), MAX(artwork_url), \
           CASE WHEN COUNT(DISTINCT source_url)=1 THEN MAX(source_url) ELSE NULL END, \
           MAX(source), MAX(source_id), MAX(isrc), COUNT(*), COALESCE(SUM(played_ms),0) \
         FROM playback_history WHERE guild_id=?1 AND requested_by=?2 AND started_at_ms>=?3 AND started_at_ms<?4 \
         GROUP BY CASE WHEN isrc IS NOT NULL AND isrc != '' THEN 'isrc:' || UPPER(isrc) \
                       WHEN source_id IS NOT NULL AND source_id != '' THEN source || ':' || source_id ELSE 'playback:' || playback_id END \
         ORDER BY COUNT(*) DESC, SUM(played_ms) DESC LIMIT ?5",
        UserQueryScope {
            guild_id,
            user_id,
            start_ms: start,
            end_ms: end,
        },
        |row| {
            Ok(
                json!({"title": row.get::<_, Option<String>>(0)?, "artist": row.get::<_, Option<String>>(1)?, "artwork_url": row.get::<_, Option<String>>(2)?, "source_url": row.get::<_, Option<String>>(3)?, "source": row.get::<_, Option<String>>(4)?, "source_id": row.get::<_, Option<String>>(5)?, "isrc": row.get::<_, Option<String>>(6)?, "request_count": row.get::<_, i64>(7)?, "played_ms": row.get::<_, i64>(8)?}),
            )
        },
        Some(RANKING_LIMIT),
    )?;
    let monthly = query_user_rows(
        &connection,
        "SELECT strftime('%Y-%m', p.started_at_ms / 1000, 'unixepoch'), COUNT(*), COALESCE(SUM(l.listened_ms),0) \
         FROM listening_history l JOIN playback_history p USING(playback_id) \
         WHERE p.guild_id=?1 AND l.user_id=?2 AND p.started_at_ms>=?3 AND p.started_at_ms<?4 \
         GROUP BY 1 ORDER BY 1",
        UserQueryScope {
            guild_id,
            user_id,
            start_ms: start,
            end_ms: end,
        },
        |row| {
            Ok(
                json!({"month": row.get::<_, Option<String>>(0)?, "playback_count": row.get::<_, i64>(1)?, "listened_ms": row.get::<_, i64>(2)?}),
            )
        },
        None,
    )?;

    Ok(json!({
        "schema_version": SCHEMA_VERSION,
        "algorithm_version": "v1.0.0",
        "guild_id": guild_id,
        "user_id": user_id,
        "year": year,
        "generated_at_ms": generated,
        "period_start_ms": start,
        "period_end_ms": end,
        "data_available_from_ms": listening_data_from,
        "is_final": is_final,
        "summary": {
            "listening": {
                "available": listening_count > 0,
                "total_listened_ms": if listening_count > 0 { Some(listened_ms) } else { None },
                "playback_count": if listening_count > 0 { Some(listening_count) } else { None },
                "unique_track_count": if listening_count > 0 { Some(unique_tracks) } else { None },
                "top_tracks": top_listened_tracks,
                "top_artists": top_listened_artists,
                "monthly": monthly,
                "data_available_from_ms": listening_data_from,
                "missing_data_is_zero": false
            },
            "requests": {
                "available": request_data_from.is_some(),
                "request_count": requested_count,
                "requested_played_ms": request_ms,
                "data_available_from_ms": request_data_from,
                "top_tracks": top_requested_tracks
            },
            "measurement_limitations": [
                "historical requester attribution is not listener data",
                "runtime_active_monotonic is approximate and does not precisely subtract pause, seek or buffering intervals",
                "records crossing UTC month or year boundaries are attributed by started_at_ms and are not split"
            ]
        }
    }))
}

fn query_json_rows<F>(
    connection: &Connection,
    sql: &str,
    guild_id: &str,
    start: i64,
    end: i64,
    map: F,
    limit: Option<i64>,
) -> Result<Vec<Value>, StoreError>
where
    F: FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<Value>,
{
    match limit {
        Some(limit) => query_rows(connection, sql, params![guild_id, start, end, limit], map),
        None => query_rows(connection, sql, params![guild_id, start, end], map),
    }
}

struct UserQueryScope<'a> {
    guild_id: &'a str,
    user_id: &'a str,
    start_ms: i64,
    end_ms: i64,
}

fn query_user_rows<F>(
    connection: &Connection,
    sql: &str,
    scope: UserQueryScope<'_>,
    map: F,
    limit: Option<i64>,
) -> Result<Vec<Value>, StoreError>
where
    F: FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<Value>,
{
    let mut statement = connection.prepare(sql)?;
    let rows = match limit {
        Some(limit) => statement.query_map(
            params![
                scope.guild_id,
                scope.user_id,
                scope.start_ms,
                scope.end_ms,
                limit
            ],
            map,
        )?,
        None => statement.query_map(
            params![scope.guild_id, scope.user_id, scope.start_ms, scope.end_ms],
            map,
        )?,
    };
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(StoreError::from)
}

fn query_rows<F, P>(
    connection: &Connection,
    sql: &str,
    parameters: P,
    map: F,
) -> Result<Vec<Value>, StoreError>
where
    F: FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<Value>,
    P: rusqlite::Params,
{
    let mut statement = connection.prepare(sql)?;
    let rows = statement.query_map(parameters, map)?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(StoreError::from)
}

fn validate_ids(guild_id: &str, user_id: Option<&str>, year: i32) -> Result<(), StoreError> {
    if guild_id.is_empty()
        || guild_id.len() > 20
        || !guild_id.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(StoreError::Arguments(
            "guild_id must be a Discord Snowflake string".to_owned(),
        ));
    }
    if let Some(user_id) = user_id
        && (user_id.is_empty()
            || user_id.len() > 20
            || !user_id.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return Err(StoreError::Arguments(
            "user_id must be a Discord Snowflake string".to_owned(),
        ));
    }
    if !(2000..=2200).contains(&year) {
        return Err(StoreError::Arguments(
            "year must be between 2000 and 2200".to_owned(),
        ));
    }
    Ok(())
}

fn period_bounds(year: i32) -> (i64, i64) {
    (
        days_from_civil(year, 1, 1) * 86_400_000,
        days_from_civil(year + 1, 1, 1) * 86_400_000,
    )
}

fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let mut year = year as i64;
    year -= i64::from(month <= 2);
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month = month as i64;
    let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day as i64 - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn utc_year(timestamp_ms: i64) -> i32 {
    let days = timestamp_ms.div_euclid(86_400_000);
    let shifted = days + 719_468;
    let era = if shifted >= 0 {
        shifted
    } else {
        shifted - 146_096
    } / 146_097;
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_piece = (5 * day_of_year + 2) / 153;
    let month = month_piece + if month_piece < 10 { 3 } else { -9 };
    year += i64::from(month <= 2);
    year as i32
}

fn unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

#[cfg(test)]
mod tests {
    use super::{generate_guild_recap, generate_user_recap, period_bounds};
    use crate::{ListenerRecord, PlaybackEvent, PlaybackRecord, import_events};
    use serde_json::{Value, json};

    fn event(
        id: &str,
        started_at_ms: i64,
        enqueue_type: &str,
        listeners: Vec<ListenerRecord>,
    ) -> PlaybackEvent {
        PlaybackEvent::new(
            PlaybackRecord {
                playback_id: id.to_owned(),
                guild_id: "123456789012345678".to_owned(),
                source: "youtube".to_owned(),
                source_id: Some("video-1".to_owned()),
                request_source: Some("spotify".to_owned()),
                request_source_id: Some("spotify-1".to_owned()),
                request_url: Some("https://open.spotify.com/track/spotify-1".to_owned()),
                source_url: Some("https://www.youtube.com/watch?v=video-1".to_owned()),
                title: Some("A track".to_owned()),
                artist: Some("An artist".to_owned()),
                artwork_url: None,
                duration_ms: Some(60_000),
                isrc: None,
                requested_by: Some("987654321012345678".to_owned()),
                started_at_ms,
                ended_at_ms: started_at_ms + 10_000,
                played_ms: 10_000,
                end_reason: "completed".to_owned(),
                enqueue_type: enqueue_type.to_owned(),
                played_ms_quality: "legacy_estimate".to_owned(),
            },
            listeners,
        )
    }

    #[test]
    fn recap_keeps_request_and_listener_data_separate_and_applies_utc_year_boundaries() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("recap.sqlite3");
        let (start, end) = period_bounds(2024);
        let mut inside_listeners = vec![
            ListenerRecord {
                user_id: "111111111111111111".to_owned(),
                listened_ms: 5_000,
            },
            ListenerRecord {
                user_id: "222222222222222222".to_owned(),
                listened_ms: 4_000,
            },
            ListenerRecord {
                user_id: "000000000000000001".to_owned(),
                listened_ms: 1_000,
            },
        ];
        inside_listeners.extend((4..=11).map(|id| ListenerRecord {
            user_id: format!("{id:018}"),
            listened_ms: 1,
        }));
        import_events(
            &database,
            "recap-fixture",
            &[
                event("inside", start + 1000, "manual", inside_listeners),
                event(
                    "loop-estimated",
                    start + 2000,
                    "loop_heuristic",
                    vec![
                        ListenerRecord {
                            user_id: "111111111111111111".to_owned(),
                            listened_ms: 6_000,
                        },
                        ListenerRecord {
                            user_id: "333333333333333333".to_owned(),
                            listened_ms: 1_000,
                        },
                    ],
                ),
                event(
                    "next-year",
                    end,
                    "manual",
                    vec![ListenerRecord {
                        user_id: "444444444444444444".to_owned(),
                        listened_ms: 999_999,
                    }],
                ),
            ],
        )
        .unwrap();

        let server = generate_guild_recap(&database, "123456789012345678", 2024).unwrap();
        assert_eq!(server["summary"]["playback_count"], json!(2));
        // The summary count includes any row with requested_by, including loops.
        assert_eq!(server["summary"]["request_count"], json!(2));
        assert_eq!(server["summary"]["loop_replays"]["estimated"], json!(1));
        // Keep request_count backward-compatible while exposing all attributed
        // playback rows, including repeats, through play_count.
        assert_eq!(
            server["summary"]["top_requesters"][0]["request_count"],
            json!(1)
        );
        assert_eq!(
            server["summary"]["top_requesters"][0]["play_count"],
            json!(2)
        );
        assert_eq!(
            server["summary"]["top_requesters"][0]["loop_play_count"],
            json!(1)
        );
        assert_eq!(
            server["summary"]["top_requesters"][0]["measured_loop_play_count"],
            json!(0)
        );
        assert_eq!(
            server["summary"]["top_requesters"][0]["estimated_loop_play_count"],
            json!(1)
        );
        assert_eq!(server["summary"]["active_listener_count"], json!(12));
        assert_eq!(
            server["summary"]["top_listeners"][0],
            json!({"user_id": "111111111111111111", "listened_ms": 11_000, "play_count": 2, "repeat_play_count": 1, "measured_repeat_play_count": 0, "estimated_repeat_play_count": 1})
        );
        assert_eq!(
            server["summary"]["top_listeners"][1],
            json!({"user_id": "222222222222222222", "listened_ms": 4_000, "play_count": 1, "repeat_play_count": 0, "measured_repeat_play_count": 0, "estimated_repeat_play_count": 0})
        );
        assert_eq!(
            server["summary"]["top_listeners"][2],
            json!({"user_id": "333333333333333333", "listened_ms": 1_000, "play_count": 1, "repeat_play_count": 1, "measured_repeat_play_count": 0, "estimated_repeat_play_count": 1})
        );
        assert_eq!(
            server["summary"]["top_listeners"].as_array().unwrap().len(),
            3
        );

        let personal =
            generate_user_recap(&database, "123456789012345678", "987654321012345678", 2024)
                .unwrap();
        assert_eq!(personal["summary"]["requests"]["request_count"], json!(2));
        assert_eq!(personal["summary"]["listening"]["available"], json!(false));
        assert_eq!(
            personal["summary"]["listening"]["total_listened_ms"],
            Value::Null
        );
    }

    #[test]
    fn guild_recap_does_not_infer_top_listeners_without_listening_rows() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("recap-no-listeners.sqlite3");
        let (start, _) = period_bounds(2024);
        import_events(
            &database,
            "recap-without-listeners",
            &[event(
                "playback-without-listeners",
                start + 1000,
                "manual",
                vec![],
            )],
        )
        .unwrap();

        let recap = generate_guild_recap(&database, "123456789012345678", 2024).unwrap();
        assert_eq!(recap["summary"]["top_listeners"], json!([]));
        assert_eq!(
            recap["summary"]["listening_coverage"]["available"],
            json!(false)
        );
    }
}
