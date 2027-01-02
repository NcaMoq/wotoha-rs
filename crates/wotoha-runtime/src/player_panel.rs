use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use dashmap::DashMap;
use serenity::all::{
    ButtonStyle, ChannelId, CreateActionRow, CreateAllowedMentions, CreateButton,
    CreateComponentV2, CreateMessage, CreateSectionAccessory, EditMessage, EmojiId, MessageFlags,
    MessageId, ReactionType,
};
#[cfg(test)]
use serenity::builder::CreateInteractionResponseFollowup;
use tokio::sync::{Mutex, OwnedMutexGuard};
use tokio::task::AbortHandle;
use wotoha_contracts::{GuildKey, NowPlayingSnapshot, UserKey};
use wotoha_core::{QueuePreview, TrackMetadata, TrackRequestId, ui::*};
use wotoha_telemetry::HistoryPanelSummary;

use crate::avatar_emoji::{AvatarEmoji, parse_avatar_emoji_name};

const WOTOHA_INVITE_URL: &str =
    "https://discord.com/oauth2/authorize?client_id=1238488423208063107";
const MAX_PANEL_TEXT_CHARS: usize = 4_000;
const MAX_DISPLAY_URL_CHARS: usize = 2_048;

#[derive(Clone, Debug)]
pub(crate) struct PlayerPanelEntry {
    pub channel_id: ChannelId,
    pub message_id: MessageId,
    pub request_id: Option<TrackRequestId>,
    pub last_payload: String,
    pub generation: u64,
    pub history_session_id: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct IdlePlayerPanel {
    pub channel_id: ChannelId,
    pub message_id: MessageId,
    pub session_ended: bool,
    pub history_session_id: Option<String>,
    pub render_key: String,
    pub history_link_rejected: bool,
}

pub(crate) fn idle_panel_should_delete_on_play(
    panel: &IdlePlayerPanel,
    session_ended: bool,
) -> bool {
    !panel.session_ended && !session_ended
}

struct EndFollowupState {
    request_id: TrackRequestId,
    generation: u64,
    abort: Option<AbortHandle>,
}

#[derive(Default)]
pub(crate) struct PlayerPanelRegistry {
    entries: DashMap<GuildKey, PlayerPanelEntry>,
    idle_entries: DashMap<GuildKey, IdlePlayerPanel>,
    locks: DashMap<GuildKey, Arc<Mutex<()>>>,
    epochs: DashMap<GuildKey, Arc<AtomicU64>>,
    end_followups: DashMap<GuildKey, EndFollowupState>,
    next_generation: AtomicU64,
}

impl PlayerPanelRegistry {
    pub async fn lock(&self, guild_id: GuildKey) -> OwnedMutexGuard<()> {
        self.locks
            .entry(guild_id)
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
            .lock_owned()
            .await
    }

    pub fn get(&self, guild_id: GuildKey) -> Option<PlayerPanelEntry> {
        self.entries.get(&guild_id).map(|entry| entry.clone())
    }

    pub fn contains(&self, guild_id: GuildKey) -> bool {
        self.entries.contains_key(&guild_id)
    }

    pub fn idle(&self, guild_id: GuildKey) -> Option<IdlePlayerPanel> {
        self.idle_entries
            .get(&guild_id)
            .map(|entry| entry.value().clone())
    }

    pub fn idle_guild_ids(&self) -> Vec<GuildKey> {
        self.idle_entries.iter().map(|entry| *entry.key()).collect()
    }

    pub fn set_idle(&self, guild_id: GuildKey, panel: IdlePlayerPanel) {
        self.idle_entries.insert(guild_id, panel);
    }

    pub fn remove_idle(&self, guild_id: GuildKey) -> Option<IdlePlayerPanel> {
        self.idle_entries.remove(&guild_id).map(|(_, panel)| panel)
    }

    pub fn remove_idle_message(&self, guild_id: GuildKey, message_id: MessageId) -> bool {
        self.idle_entries
            .remove_if(&guild_id, |_, panel| panel.message_id == message_id)
            .is_some()
    }

    pub fn register_if_absent(
        &self,
        guild_id: GuildKey,
        mut entry: PlayerPanelEntry,
    ) -> Option<u64> {
        let map_entry = self.entries.entry(guild_id);
        let dashmap::mapref::entry::Entry::Vacant(map_entry) = map_entry else {
            return None;
        };
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed) + 1;
        entry.generation = generation;
        map_entry.insert(entry);
        Some(generation)
    }

    pub fn remove(&self, guild_id: GuildKey) -> Option<PlayerPanelEntry> {
        self.entries.remove(&guild_id).map(|(_, entry)| entry)
    }

    pub fn remove_generation(&self, guild_id: GuildKey, generation: u64) -> bool {
        self.entries
            .remove_if(&guild_id, |_, entry| entry.generation == generation)
            .is_some()
    }

    pub fn update(&self, guild_id: GuildKey, updated: PlayerPanelEntry) -> bool {
        let Some(mut entry) = self.entries.get_mut(&guild_id) else {
            return false;
        };
        if entry.generation != updated.generation {
            return false;
        }
        *entry = updated;
        true
    }

    pub fn claim_end_followup(
        &self,
        guild_id: GuildKey,
        request_id: TrackRequestId,
    ) -> Option<u64> {
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed) + 1;
        match self.end_followups.entry(guild_id) {
            dashmap::mapref::entry::Entry::Occupied(mut entry) => {
                if entry.get().request_id == request_id {
                    return None;
                }
                if let Some(abort) = &entry.get().abort {
                    abort.abort();
                }
                entry.insert(EndFollowupState {
                    request_id,
                    generation,
                    abort: None,
                });
            }
            dashmap::mapref::entry::Entry::Vacant(entry) => {
                entry.insert(EndFollowupState {
                    request_id,
                    generation,
                    abort: None,
                });
            }
        }
        Some(generation)
    }

    pub fn set_end_followup_abort(
        &self,
        guild_id: GuildKey,
        generation: u64,
        abort: AbortHandle,
    ) -> bool {
        let Some(mut state) = self.end_followups.get_mut(&guild_id) else {
            abort.abort();
            return false;
        };
        if state.generation != generation {
            abort.abort();
            return false;
        }
        state.abort = Some(abort);
        true
    }

    pub fn end_followup_is_current(&self, guild_id: GuildKey, generation: u64) -> bool {
        self.end_followups
            .get(&guild_id)
            .is_some_and(|state| state.generation == generation)
    }

    pub fn finish_end_followup(&self, guild_id: GuildKey, generation: u64) {
        self.end_followups
            .remove_if(&guild_id, |_, state| state.generation == generation);
    }

    pub fn clear_end_followup(&self, guild_id: GuildKey) {
        if let Some((_, state)) = self.end_followups.remove(&guild_id)
            && let Some(abort) = state.abort
        {
            abort.abort();
        }
    }

    pub fn epoch(&self, guild_id: GuildKey) -> u64 {
        self.epochs
            .entry(guild_id)
            .or_insert_with(|| Arc::new(AtomicU64::new(0)))
            .load(Ordering::Acquire)
    }

    pub fn disconnect_epoch(&self, guild_id: GuildKey) -> (u64, Option<PlayerPanelEntry>) {
        let epoch = self
            .epochs
            .entry(guild_id)
            .or_insert_with(|| Arc::new(AtomicU64::new(0)))
            .fetch_add(1, Ordering::AcqRel)
            + 1;
        (epoch, self.remove(guild_id))
    }

    pub fn guild_ids(&self) -> Vec<GuildKey> {
        self.entries.iter().map(|entry| *entry.key()).collect()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PlayReplyVisibility {
    PublicPanel,
    PrivateReply,
}

pub(crate) fn play_reply_visibility(has_panel: bool) -> PlayReplyVisibility {
    if has_panel {
        PlayReplyVisibility::PrivateReply
    } else {
        PlayReplyVisibility::PublicPanel
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PanelEditDecision {
    Edit,
    Repost,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PanelHttpFailureAction {
    RepostOnce,
    Retry,
    Drop,
}

pub(crate) fn repost_failure_should_edit_old_panel(
    message_missing: bool,
    failure_action: PanelHttpFailureAction,
) -> bool {
    !message_missing && failure_action != PanelHttpFailureAction::Retry
}

pub(crate) fn edit_or_repost(
    track_changed: bool,
    latest_message_check_succeeded: bool,
    panel_is_latest_message: bool,
) -> PanelEditDecision {
    if track_changed && latest_message_check_succeeded && !panel_is_latest_message {
        PanelEditDecision::Repost
    } else {
        PanelEditDecision::Edit
    }
}

pub(crate) fn track_changed(
    previous_request_id: Option<TrackRequestId>,
    current_request_id: TrackRequestId,
) -> bool {
    previous_request_id != Some(current_request_id)
}

pub(crate) fn panel_http_failure_action(
    status_code: Option<u16>,
    unknown_message: bool,
) -> PanelHttpFailureAction {
    if unknown_message {
        PanelHttpFailureAction::RepostOnce
    } else if status_code.is_none_or(|status| status == 429 || status >= 500) {
        PanelHttpFailureAction::Retry
    } else {
        PanelHttpFailureAction::Drop
    }
}

pub(crate) fn publication_is_current(
    start_epoch: u64,
    current_epoch: u64,
    playback_active: bool,
) -> bool {
    start_epoch == current_epoch && playback_active
}

pub(crate) struct PlayerPanelView<'a> {
    pub now_playing: &'a NowPlayingSnapshot,
    pub queue: Option<&'a QueuePreview>,
    pub requesters: &'a HashMap<TrackRequestId, UserKey>,
    pub requested_by: Option<UserKey>,
    pub requested_avatar: Option<&'a AvatarEmoji>,
    pub looping: bool,
    pub shuffle: bool,
    pub automix: bool,
}

pub(crate) fn render_player_panel(view: &PlayerPanelView<'_>) -> Vec<CreateComponentV2> {
    let linked = render_player_panel_with_title_link(view, true);
    if component_count(&linked) <= 40 && component_text_len(&linked) <= MAX_PANEL_TEXT_CHARS {
        return linked;
    }

    let unlinked = render_player_panel_with_title_link(view, false);
    if component_count(&unlinked) <= 40 && component_text_len(&unlinked) <= MAX_PANEL_TEXT_CHARS {
        return unlinked;
    }

    last_resort_panel_components(
        view.queue,
        view.requesters,
        view.now_playing.expected_end_unix_seconds,
        view.looping,
        view.shuffle,
        view.automix,
    )
}

fn last_resort_panel_components(
    queue: Option<&QueuePreview>,
    requesters: &HashMap<TrackRequestId, UserKey>,
    expected_end_unix_seconds: Option<i64>,
    looping: bool,
    shuffle: bool,
    automix: bool,
) -> Vec<CreateComponentV2> {
    let mut components = vec![
        CreateComponentV2::text_display("再生中"),
        CreateComponentV2::separator(true, 1),
    ];
    if let Some(queue) = queue_text(queue, requesters, expected_end_unix_seconds, looping) {
        components.push(CreateComponentV2::text_display(queue));
    }
    components.push(player_action_row(looping, shuffle, automix));
    vec![CreateComponentV2::container_with_accent(
        components, COLOR_INFO,
    )]
}

fn render_player_panel_with_title_link(
    view: &PlayerPanelView<'_>,
    include_title_link: bool,
) -> Vec<CreateComponentV2> {
    let metadata = &view.now_playing.metadata;
    let title = display_text(&metadata.title, 120);
    let artist = display_text(&metadata.author, 80);
    let attachment = view.now_playing.provider_id.as_ref() == "discord";
    let provider = if attachment {
        String::new()
    } else {
        provider_display_line(view.now_playing.provider_id.as_ref(), metadata.uri.as_ref())
    };
    let escaped_url = include_title_link
        .then(|| public_display_url(metadata.uri.as_ref()))
        .flatten()
        .map(|uri| escape_markdown_url(&uri))
        .filter(|uri| uri.chars().count() <= MAX_DISPLAY_URL_CHARS);
    let title_text = if title.is_empty() && attachment {
        Some("**添付ファイル**".to_owned())
    } else {
        (!title.is_empty()).then(|| match escaped_url {
            Some(uri) => {
                format!("**[{}]({})**", escape_markdown(&title), uri)
            }
            _ => format!("**{}**", escape_markdown(&title)),
        })
    };
    let artist_duration = artist_duration_text(&artist, metadata.duration);
    let requester_line = requester_line_text(view.requested_by, view.requested_avatar);

    let mut track_displays = Vec::with_capacity(3);
    if !provider.is_empty() {
        track_displays.push(CreateComponentV2::text_display(provider));
    }
    if let Some(title_text) = title_text {
        track_displays.push(CreateComponentV2::text_display(escape_line_start_marker(
            &title_text,
        )));
    }
    if !artist_duration.is_empty() {
        track_displays.push(CreateComponentV2::text_display(artist_duration));
    }
    let track_components = if let Some(thumbnail_url) = metadata
        .thumbnail_url
        .as_deref()
        .and_then(safe_thumbnail_url)
    {
        vec![CreateComponentV2::section(
            track_displays,
            CreateSectionAccessory::thumbnail(thumbnail_url, (!title.is_empty()).then_some(title)),
        )]
    } else {
        track_displays
    };

    let mut components = track_components;
    if !requester_line.is_empty() {
        components.push(CreateComponentV2::text_display(requester_line));
    }
    components.push(CreateComponentV2::separator(true, 1));
    if let Some(queue) = queue_text(
        view.queue,
        view.requesters,
        view.now_playing.expected_end_unix_seconds,
        view.looping,
    ) {
        components.push(CreateComponentV2::text_display(queue));
    }
    components.push(player_action_row(view.looping, view.shuffle, view.automix));

    vec![CreateComponentV2::container_with_accent(
        components, COLOR_INFO,
    )]
}

pub(crate) fn idle_panel_components() -> Vec<CreateComponentV2> {
    vec![CreateComponentV2::container_with_accent(
        vec![CreateComponentV2::text_display("再生中の曲はありません")],
        COLOR_INFO,
    )]
}

#[cfg(test)]
pub(crate) fn player_panel_followup(
    components: Vec<CreateComponentV2>,
) -> CreateInteractionResponseFollowup {
    CreateInteractionResponseFollowup::new()
        .flags(MessageFlags::IS_COMPONENTS_V2)
        .allowed_mentions(CreateAllowedMentions::new())
        .components_v2(components)
}

pub(crate) fn player_panel_message(components: Vec<CreateComponentV2>) -> CreateMessage {
    CreateMessage::new()
        .flags(MessageFlags::IS_COMPONENTS_V2)
        .allowed_mentions(CreateAllowedMentions::new())
        .components_v2(components)
}

pub(crate) fn player_panel_edit(components: Vec<CreateComponentV2>) -> EditMessage {
    EditMessage::new()
        .allowed_mentions(CreateAllowedMentions::new())
        .components_v2(components)
}

pub(crate) fn player_panel_idle_edit() -> EditMessage {
    player_panel_edit(idle_panel_components())
}

pub(crate) fn player_panel_history_idle_render_key(
    summary: Option<&HistoryPanelSummary>,
) -> String {
    let mut lines = vec!["再生中の曲はありません".to_owned()];
    if let Some(summary) = summary.filter(|summary| summary.play_count > 0) {
        lines.push(history_played_text(summary));
        if let Some(url) = summary
            .public_url
            .as_deref()
            .filter(|url| valid_history_button_url(url))
        {
            lines.push(url.to_owned());
        }
    }
    lines.join("\n")
}

pub(crate) fn player_panel_history_idle_edit(summary: Option<&HistoryPanelSummary>) -> EditMessage {
    let mut components = vec![CreateComponentV2::text_display("再生中の曲はありません")];
    if let Some(summary) = summary.filter(|summary| summary.play_count > 0) {
        components.push(CreateComponentV2::text_display(history_played_text(
            summary,
        )));
        if let Some(url) = summary
            .public_url
            .as_deref()
            .filter(|url| valid_history_button_url(url))
        {
            components.push(CreateComponentV2::action_row(CreateActionRow::Buttons(
                vec![CreateButton::new_link(url).label("セッション履歴")],
            )));
        }
    }
    player_panel_edit(vec![CreateComponentV2::container_with_accent(
        components, COLOR_INFO,
    )])
}

fn history_played_text(summary: &HistoryPanelSummary) -> String {
    let total = summary.total_played_ms;
    let count = summary.play_count;
    if total < 60_000 {
        return format!("{count}曲を再生しました");
    }
    let minutes = total / 60_000;
    let duration = if minutes < 60 {
        format!("{minutes}分")
    } else {
        let hours = minutes / 60;
        let remainder = minutes % 60;
        if remainder == 0 {
            format!("{hours}時間")
        } else {
            format!("{hours}時間{remainder}分")
        }
    };
    format!("{count}曲を{duration}再生しました")
}

fn valid_history_button_url(value: &str) -> bool {
    wotoha_telemetry::is_valid_public_history_url(value)
}

fn artist_duration_text(artist: &str, duration: Option<Duration>) -> String {
    let artist = if artist.is_empty() {
        String::new()
    } else {
        escape_line_start_marker(&escape_markdown(artist))
    };
    match (artist.is_empty(), duration) {
        (false, Some(duration)) => format!("{artist}　`{}`", format_track_duration(duration)),
        (false, None) => artist,
        (true, Some(duration)) => format!("`{}`", format_track_duration(duration)),
        (true, None) => String::new(),
    }
}

fn format_track_duration(duration: Duration) -> String {
    let seconds = duration.as_secs();
    let minutes = seconds / 60;
    let remainder = seconds % 60;
    if minutes >= 60 {
        format!("{}:{:02}:{remainder:02}", minutes / 60, minutes % 60)
    } else {
        format!("{minutes}:{remainder:02}")
    }
}

fn requester_line_text(
    requested_by: Option<UserKey>,
    requested_avatar: Option<&AvatarEmoji>,
) -> String {
    let Some(user) = requested_by else {
        return String::new();
    };
    let avatar = requested_avatar
        .filter(|emoji| parse_avatar_emoji_name(&emoji.name).is_some())
        .map(|emoji| format!("<:{}:{}> ", emoji.name, emoji.id))
        .unwrap_or_default();
    format!("-# {avatar}Requested by <@{}>", user.get())
}

fn queue_text(
    queue: Option<&QueuePreview>,
    requesters: &HashMap<TrackRequestId, UserKey>,
    expected_end_unix_seconds: Option<i64>,
    looping: bool,
) -> Option<String> {
    let queue = queue.filter(|queue| queue.total_queued() > 0)?;

    let mut lines = queue
        .upcoming()
        .iter()
        .take(5)
        .enumerate()
        .map(|(index, track)| {
            queue_track_line(
                index + 1,
                &track.metadata,
                queue_requester(track.request_id, requesters),
            )
        })
        .collect::<Vec<_>>();
    if queue.total_queued() > 5 {
        lines.push(format!("-# …ほか{}曲", queue.total_queued() - 5));
    }
    Some(format!(
        "{}\n{}",
        queue_heading(expected_end_unix_seconds, looping),
        lines.join("\n")
    ))
}

fn queue_heading(expected_end_unix_seconds: Option<i64>, looping: bool) -> String {
    match (looping, expected_end_unix_seconds) {
        (false, Some(end)) => format!("次に再生　<t:{end}:R>"),
        _ => "次に再生".to_owned(),
    }
}

fn queue_track_line(
    index: usize,
    metadata: &TrackMetadata,
    requested_by: Option<UserKey>,
) -> String {
    let mut parts = Vec::with_capacity(2);
    let title = display_text(&metadata.title, 45);
    if !title.is_empty() {
        parts.push(escape_markdown(&title));
    }
    let artist = display_text(&metadata.author, 24);
    if !artist.is_empty() {
        parts.push(escape_markdown(&artist));
    }
    let mut line = format!("-# {index}.");
    if !parts.is_empty() {
        line.push(' ');
        line.push_str(&escape_line_start_marker(&parts.join(" — ")));
    }
    if let Some(duration) = metadata.duration {
        line.push('　');
        line.push('`');
        line.push_str(&format_track_duration(duration));
        line.push('`');
    }
    if let Some(user) = requested_by {
        line.push_str(&format!("　<@{}>", user.get()));
    }
    line
}

fn queue_requester(
    request_id: TrackRequestId,
    requesters: &HashMap<TrackRequestId, UserKey>,
) -> Option<UserKey> {
    requesters.get(&request_id).copied()
}

pub(crate) fn display_text(text: &str, max_chars: usize) -> String {
    truncate_chars(
        &text
            .chars()
            .map(|character| {
                if character.is_control() || matches!(character, '\n' | '\r') {
                    ' '
                } else {
                    character
                }
            })
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "),
        max_chars,
    )
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut output = text
        .chars()
        .take(max_chars.saturating_sub(1))
        .collect::<String>();
    output.push('…');
    output
}

pub(crate) fn escape_markdown(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        if matches!(
            character,
            '\\' | '*' | '_' | '~' | '`' | '|' | '>' | '[' | ']'
        ) {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

fn escape_line_start_marker(text: &str) -> String {
    let bytes = text.as_bytes();
    let digit_count = bytes
        .iter()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    let numbered_marker = digit_count > 0
        && bytes
            .get(digit_count..digit_count + 2)
            .is_some_and(|marker| matches!(marker, [b'.' | b')', b' ']));
    if numbered_marker {
        let (digits, marker_and_rest) = text.split_at(digit_count);
        return format!("{digits}\\{marker_and_rest}");
    }
    let marker_len = matches!(text.chars().next(), Some('#' | '-' | '+' | '>')).then_some(1);
    let Some(marker_len) = marker_len else {
        return text.to_owned();
    };
    let (marker, rest) = text.split_at(marker_len);
    format!("\\{marker}{rest}")
}

fn escape_markdown_url(url: &str) -> String {
    let mut escaped = String::with_capacity(url.len());
    for character in url.chars() {
        match character {
            '(' => escaped.push_str("%28"),
            ')' => escaped.push_str("%29"),
            '[' => escaped.push_str("%5B"),
            ']' => escaped.push_str("%5D"),
            '<' => escaped.push_str("%3C"),
            '>' => escaped.push_str("%3E"),
            '\\' => escaped.push_str("%5C"),
            _ => escaped.push(character),
        }
    }
    escaped
}

fn player_action_row(looping: bool, shuffle: bool, automix: bool) -> CreateComponentV2 {
    CreateComponentV2::action_row(CreateActionRow::Buttons(vec![
        player_icon_button(
            BUTTON_SKIP,
            ButtonStyle::Secondary,
            SKIP_EMOJI_NAME,
            SKIP_EMOJI_ID,
        ),
        player_icon_button(
            BUTTON_LOOP,
            mode_button_style(looping),
            LOOP_EMOJI_NAME,
            LOOP_EMOJI_ID,
        ),
        player_icon_button(
            BUTTON_SHUFFLE,
            mode_button_style(shuffle),
            SHUFFLE_EMOJI_NAME,
            SHUFFLE_EMOJI_ID,
        ),
        player_icon_button(
            BUTTON_AUTOMIX,
            mode_button_style(automix),
            AUTOMIX_EMOJI_NAME,
            AUTOMIX_EMOJI_ID,
        )
        .label(BUTTON_AUTOMIX_LABEL),
        CreateButton::new_link(WOTOHA_INVITE_URL).label(INVITE_BUTTON_LABEL),
    ]))
}

fn mode_button_style(enabled: bool) -> ButtonStyle {
    if enabled {
        ButtonStyle::Success
    } else {
        ButtonStyle::Secondary
    }
}

fn player_icon_button(
    custom_id: &str,
    style: ButtonStyle,
    emoji_name: &str,
    emoji_id: u64,
) -> CreateButton {
    CreateButton::new(custom_id)
        .style(style)
        .emoji(ReactionType::Custom {
            animated: false,
            id: EmojiId::new(emoji_id),
            name: Some(emoji_name.to_owned()),
        })
}

fn provider_display_name(provider_id: &str, track_uri: &str) -> &'static str {
    match provider_id.to_ascii_lowercase().as_str() {
        "bandcamp" => "Bandcamp",
        "niconico" => "Niconico",
        "youtube" => "YouTube",
        "soundcloud" => "SoundCloud",
        "twitch" => "Twitch",
        "vimeo" => "Vimeo",
        "x" => "X",
        _ => {
            let host = url::Url::parse(track_uri)
                .ok()
                .and_then(|url| url.host_str().map(str::to_ascii_lowercase));
            match host.as_deref() {
                Some("youtube.com" | "www.youtube.com" | "m.youtube.com" | "youtu.be") => "YouTube",
                Some("soundcloud.com" | "www.soundcloud.com") => "SoundCloud",
                Some("open.spotify.com") => "Spotify",
                Some("nicovideo.jp" | "www.nicovideo.jp") => "Niconico",
                Some("x.com" | "www.x.com") => "X",
                Some("twitch.tv" | "www.twitch.tv" | "clips.twitch.tv") => "Twitch",
                Some("vimeo.com" | "www.vimeo.com" | "player.vimeo.com") => "Vimeo",
                Some("bandcamp.com") => "Bandcamp",
                Some(host) if host.ends_with(".bandcamp.com") => "Bandcamp",
                _ => "Audio source",
            }
        }
    }
}

fn provider_display_line(provider_id: &str, track_uri: &str) -> String {
    if provider_id.eq_ignore_ascii_case("discord") {
        return String::new();
    }
    let provider = provider_display_name(provider_id, track_uri);
    let emoji = match provider {
        "Bandcamp" => Some(("bandcamp", "1563933089778892817")),
        "Niconico" => Some(("niconico", "1563933110478053548")),
        "SoundCloud" => Some(("soundcloud", "1563933135475843182")),
        "Twitch" => Some(("twitch", "1563933156657070191")),
        "Vimeo" => Some(("vimeo", "1563933178136109156")),
        "X" => Some(("x", "1563933199787360496")),
        "YouTube" => Some(("youtube", "1563933220041523251")),
        _ => None,
    };
    emoji.map_or_else(
        || format!("**{provider}**"),
        |(name, id)| format!("<:{name}:{id}> **{provider}**"),
    )
}

fn public_display_url(raw_url: &str) -> Option<String> {
    if !wotoha_core::url::is_allowed_track_url(raw_url) {
        return None;
    }
    let mut url = url::Url::parse(raw_url).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    let is_youtube = matches!(
        host.as_str(),
        "youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com" | "youtu.be"
    );
    let query = url
        .query_pairs()
        .filter(|(key, _)| {
            (is_youtube && key == "v") || (!is_youtube && !is_tracking_query_key(key))
        })
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect::<Vec<_>>();
    url.set_query(None);
    if !query.is_empty() {
        let mut pairs = url.query_pairs_mut();
        for (key, value) in query {
            pairs.append_pair(&key, &value);
        }
    }
    url.set_fragment(None);
    Some(url.to_string())
}

fn safe_thumbnail_url(raw_url: &str) -> Option<String> {
    if !wotoha_core::url::is_safe_https_url(raw_url) {
        return None;
    }
    let mut url = url::Url::parse(raw_url).ok()?;
    url.set_fragment(None);
    Some(url.to_string())
}

fn is_tracking_query_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    key == "fbclid" || key == "gclid" || key == "si" || key == "feature" || key.starts_with("utm_")
}

fn component_count(components: &[CreateComponentV2]) -> usize {
    fn count(value: &serde_json::Value) -> usize {
        match value {
            serde_json::Value::Object(object) => {
                1 + object
                    .iter()
                    .filter(|(key, _)| *key == "components")
                    .map(|(_, value)| count(value))
                    .sum::<usize>()
            }
            serde_json::Value::Array(items) => items.iter().map(count).sum(),
            _ => 0,
        }
    }
    serde_json::to_value(components).map_or(usize::MAX, |value| count(&value))
}

fn component_text_len(components: &[CreateComponentV2]) -> usize {
    fn count(value: &serde_json::Value) -> usize {
        match value {
            serde_json::Value::Object(object) => object
                .iter()
                .map(|(key, value)| {
                    if key == "content" || key == "description" || key == "label" {
                        value.as_str().map_or(0, |text| text.chars().count())
                    } else {
                        count(value)
                    }
                })
                .sum(),
            serde_json::Value::Array(items) => items.iter().map(count).sum(),
            _ => 0,
        }
    }
    serde_json::to_value(components).map_or(usize::MAX, |value| count(&value))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serenity::all::{CreateAllowedMentions, EditMessage};
    use wotoha_contracts::PlaybackId;
    use wotoha_core::{GuildPlayerState, PreparedSource, TrackRequest};

    use super::*;

    fn request(title: &str, artist: &str, index: usize) -> TrackRequest {
        request_with_details(title, artist, index, Some(Duration::from_secs(213)), None)
    }

    fn request_with_details(
        title: &str,
        artist: &str,
        index: usize,
        duration: Option<Duration>,
        thumbnail_url: Option<&str>,
    ) -> TrackRequest {
        TrackRequest::new(
            "test",
            format!("key-{index}"),
            format!("https://example.com/requested/{index}"),
            format!("https://example.com/canonical/{index}"),
            format!("https://example.com/source/{index}"),
            PreparedSource::http(
                format!("https://example.com/stream/{index}"),
                Vec::new(),
                None,
                None,
            ),
            TrackMetadata::new(
                title,
                artist,
                format!("https://www.youtube.com/watch?v=track{index}"),
                thumbnail_url.map(Into::into),
                duration,
            ),
        )
    }

    fn panel_components(
        current: &TrackRequest,
        queue: Option<&QueuePreview>,
        requested_by: Option<UserKey>,
        requested_avatar: Option<&AvatarEmoji>,
        expected_end_unix_seconds: Option<i64>,
    ) -> Vec<CreateComponentV2> {
        let requesters = HashMap::new();
        panel_components_with_requesters(
            current,
            queue,
            &requesters,
            requested_by,
            requested_avatar,
            expected_end_unix_seconds,
        )
    }

    fn panel_components_with_requesters(
        current: &TrackRequest,
        queue: Option<&QueuePreview>,
        requesters: &HashMap<TrackRequestId, UserKey>,
        requested_by: Option<UserKey>,
        requested_avatar: Option<&AvatarEmoji>,
        expected_end_unix_seconds: Option<i64>,
    ) -> Vec<CreateComponentV2> {
        let now_playing = NowPlayingSnapshot {
            playback_id: wotoha_contracts::PlaybackId::new(1),
            request_id: current.request_id,
            provider_id: current.provider_id.clone(),
            metadata: current.metadata.clone(),
            position: None,
            expected_end_unix_seconds,
        };
        render_player_panel(&PlayerPanelView {
            now_playing: &now_playing,
            queue,
            requesters,
            requested_by,
            requested_avatar,
            looping: false,
            shuffle: false,
            automix: false,
        })
    }

    fn view(state: &GuildPlayerState, current: TrackRequest, queue_limit: usize) -> String {
        let queue = state.queue_preview(queue_limit);
        serde_json::to_string(&panel_components(
            &current,
            Some(&queue),
            Some(UserKey::new(123)),
            None,
            Some(1_800_000_000),
        ))
        .expect("panel renders")
    }

    fn assert_no_removed_queue_counts(payload: &str) {
        assert!(!payload.contains("番目"));
        let has_total = payload.split('全').skip(1).any(|part| {
            let digit_count = part
                .chars()
                .take_while(|character| character.is_ascii_digit())
                .count();
            digit_count > 0 && part.chars().nth(digit_count) == Some('曲')
        });
        assert!(
            !has_total,
            "found a queue total in rendered panel: {payload}"
        );
    }

    #[test]
    fn empty_queue_omits_queue_text_but_keeps_one_separator_before_buttons() {
        let current = request("title", "artist", 0);
        let state = GuildPlayerState::default();
        let queue = state.queue_preview(5);
        let components = panel_components(
            &current,
            Some(&queue),
            Some(UserKey::new(123)),
            None,
            Some(1_800_000_000),
        );
        let payload = serde_json::to_string(&components).unwrap();
        assert!(payload.contains("artist　`3:33`"));
        assert!(!payload.contains(" ・ "));
        assert!(payload.contains("-# Requested by <@123>"));
        assert!(!payload.contains("に終了"));
        assert!(!payload.contains("<t:1800000000:R>"));
        assert!(!payload.contains("次は"));
        assert!(!payload.contains("キューは空です"));
        assert_no_removed_queue_counts(&payload);

        let CreateComponentV2::Container {
            components: children,
            ..
        } = &components[0]
        else {
            panic!("panel should contain a container")
        };
        assert_eq!(children.len(), 6);
        assert!(matches!(
            &children[0],
            CreateComponentV2::TextDisplay { .. }
        ));
        assert!(matches!(
            &children[1],
            CreateComponentV2::TextDisplay { content } if content == "**[title](https://www.youtube.com/watch?v=track0)**"
        ));
        assert!(matches!(
            &children[2],
            CreateComponentV2::TextDisplay { content } if content == "artist　`3:33`"
        ));
        assert!(matches!(
            &children[3],
            CreateComponentV2::TextDisplay { content } if content == "-# Requested by <@123>"
        ));
        assert!(matches!(&children[4], CreateComponentV2::Separator { .. }));
        assert!(matches!(&children[5], CreateComponentV2::ActionRow(_)));
        assert_eq!(
            children
                .iter()
                .filter(|child| matches!(child, CreateComponentV2::Separator { .. }))
                .count(),
            1
        );
    }

    #[test]
    fn attachment_sources_have_no_provider_line_and_show_duration() {
        let signed =
            "https://cdn.discordapp.com/attachments/1/2/private.mp3?ex=ffffffff&hm=private";
        let line = provider_display_line("discord", signed);
        assert!(line.is_empty());
        assert!(!line.contains("cdn.discordapp.com"));
        assert!(!line.contains("<:"));

        let current = TrackRequest::new(
            "discord",
            "discord:attachment:2",
            signed,
            "https://cdn.discordapp.com/attachments/1/2/private.mp3",
            signed,
            PreparedSource::http(signed, Vec::new(), None, None),
            TrackMetadata::new("private", "", signed, None, Some(Duration::from_secs(222))),
        );
        let payload = view(&GuildPlayerState::default(), current, 0);
        assert!(payload.contains("**private**"));
        assert!(payload.contains("`3:42`"));
        assert!(!payload.contains("添付ファイル"));
        assert!(!payload.contains("cdn.discordapp.com"));
        assert!(!payload.contains("hm=private"));
    }

    #[test]
    fn attachment_without_a_title_gets_a_track_block_fallback() {
        let attachment = TrackRequest::new(
            "discord",
            "discord:attachment:2",
            "https://cdn.discordapp.com/attachments/1/2/file.wav",
            "https://cdn.discordapp.com/attachments/1/2/file.wav",
            "https://cdn.discordapp.com/attachments/1/2/file.wav",
            PreparedSource::http(
                "https://cdn.discordapp.com/attachments/1/2/file.wav",
                Vec::new(),
                None,
                None,
            ),
            TrackMetadata::new("", "", "", None, None),
        );
        let payload = view(&GuildPlayerState::default(), attachment, 0);
        assert!(payload.contains("**添付ファイル**"));
        assert_eq!(payload.matches("添付ファイル").count(), 1);
    }

    #[test]
    fn last_resort_panel_uses_the_queue_block_only_when_nonempty() {
        const END: i64 = 1_800_000_000;
        let empty =
            last_resort_panel_components(None, &HashMap::new(), Some(END), false, false, false);
        let mut state = GuildPlayerState::default();
        state.enqueue(request("current", "artist", 0));
        state.enqueue(request("queued", "artist", 1));
        let queue = state.queue_preview(5);
        let queued =
            last_resort_panel_components(Some(&queue), &HashMap::new(), None, false, false, false);
        let queued_with_end = last_resort_panel_components(
            Some(&queue),
            &HashMap::new(),
            Some(END),
            false,
            false,
            false,
        );
        let queued_with_loop = last_resort_panel_components(
            Some(&queue),
            &HashMap::new(),
            Some(END),
            true,
            false,
            false,
        );

        let CreateComponentV2::Container {
            components: empty_children,
            ..
        } = &empty[0]
        else {
            panic!("fallback panel should contain a container")
        };
        assert_eq!(empty_children.len(), 3);
        assert!(matches!(
            &empty_children[0],
            CreateComponentV2::TextDisplay { content } if content == "再生中"
        ));
        assert!(matches!(
            &empty_children[1],
            CreateComponentV2::Separator { .. }
        ));
        assert!(matches!(
            &empty_children[2],
            CreateComponentV2::ActionRow(_)
        ));

        let CreateComponentV2::Container {
            components: queued_children,
            ..
        } = &queued[0]
        else {
            panic!("fallback panel should contain a container")
        };
        assert_eq!(queued_children.len(), 4);
        assert!(matches!(
            &queued_children[0],
            CreateComponentV2::TextDisplay { content } if content == "再生中"
        ));
        assert!(matches!(
            &queued_children[1],
            CreateComponentV2::Separator { .. }
        ));
        assert!(matches!(
            &queued_children[2],
            CreateComponentV2::TextDisplay { content }
                if content.contains("次に再生") && content.contains("queued — artist　`3:33`")
        ));
        assert!(matches!(
            &queued_children[3],
            CreateComponentV2::ActionRow(_)
        ));

        for panel in [&empty, &queued] {
            let CreateComponentV2::Container {
                components: children,
                ..
            } = &panel[0]
            else {
                panic!("fallback panel should contain a container")
            };
            assert_eq!(
                children
                    .iter()
                    .filter(|child| matches!(child, CreateComponentV2::Separator { .. }))
                    .count(),
                1
            );
        }

        for (panel, expected_prefix) in [
            (&queued_with_end, "次に再生　<t:1800000000:R>\n"),
            (&queued_with_loop, "次に再生\n"),
        ] {
            let CreateComponentV2::Container {
                components: children,
                ..
            } = &panel[0]
            else {
                panic!("fallback panel should contain a container")
            };
            assert!(matches!(
                &children[2],
                CreateComponentV2::TextDisplay { content }
                    if content.starts_with(expected_prefix)
            ));
        }

        assert!(!serde_json::to_string(&empty).unwrap().contains("<t:"));
        let payload =
            serde_json::to_string(&[&empty, &queued, &queued_with_end, &queued_with_loop]).unwrap();
        assert!(!payload.contains("キューは空です"));
        assert_no_removed_queue_counts(&payload);
    }

    #[test]
    fn idle_panel_has_only_the_idle_text_in_the_container() {
        let components = idle_panel_components();
        let payload = serde_json::to_value(&components).unwrap();
        let serialized = payload.to_string();

        assert_eq!(component_count(&components), 2);
        assert!(serialized.contains("再生中の曲はありません"));
        assert!(!serialized.contains("再生を終了しました"));
        assert!(!serialized.contains("buttons"));
        assert!(!serialized.contains("thumbnail"));
        assert!(!serialized.contains("次に再生"));
    }

    #[test]
    fn history_idle_panel_shows_duration_and_only_links_published_history() {
        let waiting = HistoryPanelSummary {
            session_id: "AAAAAAAAAAAAAAAAAAAAAA".to_owned(),
            play_count: 1,
            total_played_ms: 30_000,
            public_url: None,
            session_ended: false,
        };
        let waiting_payload =
            serde_json::to_string(&player_panel_history_idle_edit(Some(&waiting))).unwrap();
        assert!(waiting_payload.contains("1曲を再生しました"));
        assert!(!waiting_payload.contains("セッション履歴"));

        let published = HistoryPanelSummary {
            session_id: "AAAAAAAAAAAAAAAAAAAAAA".to_owned(),
            play_count: 12,
            total_played_ms: 7_500_000,
            public_url: Some("https://wotoha.example/s/AAAAAAAAAAAAAAAAAAAAAA".to_owned()),
            session_ended: true,
        };
        let published_payload =
            serde_json::to_string(&player_panel_history_idle_edit(Some(&published))).unwrap();
        assert!(published_payload.contains("12曲を2時間5分再生しました"));
        assert!(published_payload.contains("セッション履歴"));
        assert!(published_payload.contains("https://wotoha.example/s/AAAAAAAAAAAAAAAAAAAAAA"));
        let key_without_upload = player_panel_history_idle_render_key(Some(&waiting));
        let same_content_after_end = HistoryPanelSummary {
            session_ended: true,
            ..waiting.clone()
        };
        assert_eq!(
            key_without_upload,
            player_panel_history_idle_render_key(Some(&same_content_after_end))
        );
        assert_ne!(
            key_without_upload,
            player_panel_history_idle_render_key(Some(&published))
        );

        let invalid = HistoryPanelSummary {
            public_url: Some("http://public.example/s/AAAAAAAAAAAAAAAAAAAAAA".to_owned()),
            ..published
        };
        let invalid_payload =
            serde_json::to_string(&player_panel_history_idle_edit(Some(&invalid))).unwrap();
        assert!(!invalid_payload.contains("セッション履歴"));
    }

    #[test]
    fn renders_one_two_and_five_queue_tracks_with_durations_and_requesters() {
        for count in 1..=5 {
            let current = request("current", "artist", 0);
            let mut state = GuildPlayerState::default();
            state.enqueue(current.clone());
            for index in 1..=count {
                state.enqueue(request(&format!("queued {index}"), "artist", index));
            }
            let queue = state.queue_preview(5);
            let requesters = queue
                .upcoming()
                .iter()
                .enumerate()
                .map(|(index, track)| (track.request_id, UserKey::new(201 + index as u64)))
                .collect::<HashMap<_, _>>();
            let text = queue_text(Some(&queue), &requesters, None, false).unwrap();
            let lines = text.lines().collect::<Vec<_>>();
            assert_eq!(lines[0], "次に再生");
            assert_eq!(lines.len(), count + 1);
            for (index, line) in lines.iter().enumerate().skip(1) {
                assert_eq!(
                    *line,
                    format!(
                        "-# {index}. queued {index} — artist　`3:33`　<@{}>",
                        200 + index
                    )
                );
                assert!(line.starts_with("-# "));
            }
            if count == 2 {
                let components = panel_components_with_requesters(
                    &current,
                    Some(&queue),
                    &requesters,
                    None,
                    None,
                    None,
                );
                let CreateComponentV2::Container {
                    components: children,
                    ..
                } = &components[0]
                else {
                    panic!("panel should contain a container")
                };
                assert_eq!(children.len(), 6);
                assert!(matches!(&children[3], CreateComponentV2::Separator { .. }));
                assert!(matches!(
                    &children[4],
                    CreateComponentV2::TextDisplay { content } if content == &text
                ));
                assert!(matches!(&children[5], CreateComponentV2::ActionRow(_)));
                assert_eq!(
                    children
                        .iter()
                        .filter(|child| matches!(child, CreateComponentV2::Separator { .. }))
                        .count(),
                    1
                );
            }
            assert_no_removed_queue_counts(&text);
        }
    }

    #[test]
    fn queue_titles_keep_markdown_escaped_and_numbers_inside_subtext_rows() {
        let mut state = GuildPlayerState::default();
        state.enqueue(request("current", "artist", 0));
        let first = request("1. `First`", "", 1);
        let second = request("2  [Second]", "#Artist", 2);
        state.enqueue(first.clone());
        state.enqueue(second.clone());
        let requesters = HashMap::from([
            (first.request_id, UserKey::new(301)),
            (second.request_id, UserKey::new(302)),
        ]);
        let text = queue_text(Some(&state.queue_preview(5)), &requesters, None, false).unwrap();

        assert_eq!(
            text,
            "次に再生\n-# 1. 1\\. \\`First\\`　`3:33`　<@301>\n-# 2. 2 \\[Second\\] — #Artist　`3:33`　<@302>"
        );
        assert!(text.lines().skip(1).all(|line| line.starts_with("-# ")));
        assert!(!text.contains("]("));
    }

    #[test]
    fn queue_heading_shows_end_only_when_queued_tracks_can_start() {
        const END: i64 = 1_800_000_000;
        assert_eq!(
            queue_heading(Some(END), false),
            "次に再生　<t:1800000000:R>"
        );
        assert_eq!(queue_heading(None, false), "次に再生");
        assert_eq!(queue_heading(Some(END), true), "次に再生");

        let mut state = GuildPlayerState::default();
        state.enqueue(request("current", "artist", 0));
        state.enqueue(request("queued", "artist", 1));
        let queue = state.queue_preview(5);
        let without_end = queue_text(Some(&queue), &HashMap::new(), None, false).unwrap();
        let with_end = queue_text(Some(&queue), &HashMap::new(), Some(END), false).unwrap();
        let with_loop = queue_text(Some(&queue), &HashMap::new(), Some(END), true).unwrap();
        assert!(without_end.starts_with("次に再生\n"));
        assert!(with_end.starts_with("次に再生　<t:1800000000:R>\n"));
        assert!(with_loop.starts_with("次に再生\n"));
        assert_ne!(with_end, without_end);
        assert_ne!(with_end, with_loop);
        assert!(queue_text(None, &HashMap::new(), Some(END), false).is_none());
    }

    #[test]
    fn queue_content_escapes_nested_markers_without_backslashes_before_letters_or_digits() {
        let current = request("1. list", "12) list", 0);
        let mut state = GuildPlayerState::default();
        state.enqueue(current.clone());
        for (index, (title, artist)) in [
            ("1. First", "1. list"),
            ("12) list", "12) list"),
            ("# x", "# x"),
            ("- x", "- x"),
            ("a_b*c", "a_b*c"),
        ]
        .into_iter()
        .enumerate()
        {
            state.enqueue(request(title, artist, index + 1));
        }
        let queue = state.queue_preview(5);
        let queue_text = queue_text(Some(&queue), &HashMap::new(), None, false).unwrap();
        assert_eq!(
            queue_text,
            "次に再生\n-# 1. 1\\. First — 1. list　`3:33`\n-# 2. 12\\) list — 12) list　`3:33`\n-# 3. \\# x — # x　`3:33`\n-# 4. \\- x — - x　`3:33`\n-# 5. a\\_b\\*c — a\\_b\\*c　`3:33`"
        );
        assert!(
            queue_text
                .lines()
                .skip(1)
                .all(|line| line.starts_with("-# "))
        );

        for (index, artist) in ["1. list", "12) list", "# x", "- x", "a_b*c"]
            .into_iter()
            .enumerate()
        {
            let metadata = TrackMetadata::new(
                "",
                artist,
                "https://example.com/track",
                None,
                Some(Duration::from_secs(213)),
            );
            assert_eq!(
                queue_track_line(index + 6, &metadata, None),
                format!(
                    "-# {}. {}　`3:33`",
                    index + 6,
                    escape_line_start_marker(&escape_markdown(artist))
                )
            );
        }

        let components = panel_components(&current, Some(&queue), None, None, None);
        let payload = serde_json::to_value(components).unwrap();
        fn assert_no_backslash_before_ascii_alphanumeric(value: &serde_json::Value) {
            match value {
                serde_json::Value::String(text) => {
                    assert!(
                        !text
                            .as_bytes()
                            .windows(2)
                            .any(|pair| { pair[0] == b'\\' && pair[1].is_ascii_alphanumeric() }),
                        "found a backslash before a letter or digit in {text:?}"
                    );
                }
                serde_json::Value::Array(values) => {
                    values
                        .iter()
                        .for_each(assert_no_backslash_before_ascii_alphanumeric);
                }
                serde_json::Value::Object(values) => {
                    values
                        .values()
                        .for_each(assert_no_backslash_before_ascii_alphanumeric);
                }
                _ => {}
            }
        }
        assert_no_backslash_before_ascii_alphanumeric(&payload);
    }

    #[test]
    fn renders_six_and_512_tracks_with_five_lines_and_overflow_count() {
        for count in [6, 512] {
            let current = request("current", "artist", 0);
            let mut state = GuildPlayerState::default();
            state.enqueue(current.clone());
            for index in 1..=count {
                state.enqueue(request(&format!("queued {index}"), "artist", index));
            }
            let queue = state.queue_preview(5);
            let queue_rendered_text =
                queue_text(Some(&queue), &HashMap::new(), None, false).unwrap();
            assert!(
                queue_rendered_text
                    .lines()
                    .skip(1)
                    .all(|line| line.starts_with("-# "))
            );
            let now_playing = NowPlayingSnapshot {
                playback_id: PlaybackId::new(1),
                request_id: current.request_id,
                provider_id: current.provider_id,
                metadata: current.metadata,
                position: None,
                expected_end_unix_seconds: None,
            };
            let payload = serde_json::to_string(&render_player_panel(&PlayerPanelView {
                now_playing: &now_playing,
                queue: Some(&queue),
                requesters: &HashMap::new(),
                requested_by: None,
                requested_avatar: None,
                looping: false,
                shuffle: true,
                automix: true,
            }))
            .unwrap();
            assert!(payload.contains(&format!("-# …ほか{}曲", count - 5)));
            assert!(!payload.contains(" ・ "));
            assert!(payload.contains("queued 5"));
            assert!(!payload.contains("queued 6\\n"));
            assert_no_removed_queue_counts(&payload);
        }
    }

    #[test]
    fn long_markdown_metadata_stays_inside_component_and_text_limits() {
        let current = TrackRequest::new(
            "test",
            "long-key",
            "https://example.com/requested",
            "https://example.com/canonical",
            "https://example.com/source",
            PreparedSource::http("https://example.com/stream", Vec::new(), None, None),
            TrackMetadata::new(
                format!("{}*_`[]()!", "very long title ".repeat(50)),
                format!("{}*_`[]()!", "very long artist ".repeat(50)),
                format!("https://www.youtube.com/watch?v={}", "x".repeat(1_900)),
                None,
                Some(Duration::from_secs(213)),
            ),
        );
        let mut state = GuildPlayerState::default();
        state.enqueue(current.clone());
        for index in 1..=5 {
            state.enqueue(request(
                &format!("{}*_`[]()!", "queue ".repeat(30)),
                "*artist*",
                index,
            ));
        }
        let now_playing = NowPlayingSnapshot {
            playback_id: PlaybackId::new(1),
            request_id: current.request_id,
            provider_id: current.provider_id,
            metadata: current.metadata,
            position: None,
            expected_end_unix_seconds: Some(1_800_000_000),
        };
        let components = render_player_panel(&PlayerPanelView {
            now_playing: &now_playing,
            queue: Some(&state.queue_preview(5)),
            requesters: &HashMap::new(),
            requested_by: Some(UserKey::new(123)),
            requested_avatar: None,
            looping: true,
            shuffle: false,
            automix: true,
        });
        assert!(component_count(&components) <= 40);
        assert!(component_text_len(&components) <= MAX_PANEL_TEXT_CHARS);
        let payload = serde_json::to_string(&components).unwrap();
        assert!(payload.contains("\\\\*"));
    }

    #[test]
    fn linked_title_escapes_markdown_delimiters_in_the_url() {
        assert_eq!(
            escape_markdown_url("https://example.com/a_(b)[c]"),
            "https://example.com/a_%28b%29%5Bc%5D"
        );
    }

    #[test]
    fn thumbnail_section_has_at_most_three_text_displays_and_keeps_avatar_in_payload() {
        let emoji = AvatarEmoji {
            name: "u_123_abcdef01".to_owned(),
            id: 456,
        };
        let current = request_with_details(
            "Title",
            "Artist",
            8,
            Some(Duration::from_secs(131)),
            Some("https://example.com/thumbnail.jpg"),
        );
        let components = panel_components(
            &current,
            None,
            Some(UserKey::new(123)),
            Some(&emoji),
            Some(1_800_000_000),
        );
        let CreateComponentV2::Container {
            components: children,
            ..
        } = &components[0]
        else {
            panic!("panel should contain a container")
        };
        let CreateComponentV2::Section {
            components: texts,
            accessory,
        } = &children[0]
        else {
            panic!("thumbnail track should use a section")
        };
        assert!(matches!(
            accessory,
            serenity::builder::CreateSectionAccessory::Thumbnail(_)
        ));
        assert_eq!(texts.len(), 3);
        assert!(matches!(
            &texts[0],
            CreateComponentV2::TextDisplay { content }
                if content == "<:youtube:1563933220041523251> **YouTube**"
        ));
        let CreateComponentV2::TextDisplay { content } = &texts[1] else {
            panic!("title should have a separate text display")
        };
        assert_eq!(
            content,
            "**[Title](https://www.youtube.com/watch?v=track8)**"
        );
        let CreateComponentV2::TextDisplay { content } = &texts[2] else {
            panic!("artist and duration should have a separate text display")
        };
        assert_eq!(content, "Artist　`2:11`");
        assert!(matches!(
            &children[1],
            CreateComponentV2::TextDisplay { content }
                if content == "-# <:u_123_abcdef01:456> Requested by <@123>"
        ));
        assert!(matches!(&children[2], CreateComponentV2::Separator { .. }));
        assert!(matches!(&children[3], CreateComponentV2::ActionRow(_)));
        assert_eq!(
            children
                .iter()
                .filter(|child| matches!(child, CreateComponentV2::Separator { .. }))
                .count(),
            1
        );
        let payload = serde_json::to_string(&components).unwrap();
        assert!(payload.contains("<:u_123_abcdef01:456>"));
        assert!(!payload.contains("に終了"));
        assert!(payload.contains("https://example.com/thumbnail.jpg"));
    }

    #[test]
    fn requester_line_is_omitted_without_user_and_avatar_is_optional() {
        let emoji = AvatarEmoji {
            name: "u_123_abcdef01".to_owned(),
            id: 456,
        };
        assert_eq!(
            requester_line_text(Some(UserKey::new(123)), Some(&emoji)),
            "-# <:u_123_abcdef01:456> Requested by <@123>"
        );
        assert_eq!(
            requester_line_text(Some(UserKey::new(123)), None),
            "-# Requested by <@123>"
        );
        assert!(requester_line_text(None, Some(&emoji)).is_empty());
    }

    #[test]
    fn all_optional_title_artist_duration_end_and_requester_combinations_render_without_gaps() {
        for has_title in [false, true] {
            for has_artist in [false, true] {
                for has_duration in [false, true] {
                    for has_end in [false, true] {
                        for has_requester in [false, true] {
                            let title = if has_title { "Title" } else { "" };
                            let artist = if has_artist { "Artist" } else { "" };
                            let duration = has_duration.then_some(Duration::from_secs(131));
                            let current = request_with_details(
                                title,
                                artist,
                                0,
                                duration,
                                Some("https://example.com/thumbnail.jpg"),
                            );
                            let title_text = has_title
                                .then_some("**[Title](https://www.youtube.com/watch?v=track0)**");
                            let artist_line = artist_duration_text(artist, duration);
                            let requester_line = requester_line_text(
                                has_requester.then_some(UserKey::new(123)),
                                None,
                            );
                            let expected_artist = match (has_artist, has_duration) {
                                (true, true) => "Artist　`2:11`",
                                (true, false) => "Artist",
                                (false, true) => "`2:11`",
                                (false, false) => "",
                            };
                            let expected_requester = match has_requester {
                                true => "-# Requested by <@123>",
                                false => "",
                            };
                            assert_eq!(artist_line, expected_artist);
                            assert_eq!(requester_line, expected_requester);
                            let components = panel_components(
                                &current,
                                None,
                                has_requester.then_some(UserKey::new(123)),
                                None,
                                has_end.then_some(1_800_000_000),
                            );
                            let payload = serde_json::to_string(&components).unwrap();
                            assert!(!payload.contains("に終了"));
                            let CreateComponentV2::Container {
                                components: children,
                                ..
                            } = &components[0]
                            else {
                                panic!("panel should contain a container")
                            };
                            let mut expected_track_texts = vec![provider_display_line(
                                &current.provider_id,
                                &current.metadata.uri,
                            )];
                            if let Some(title_text) = title_text {
                                expected_track_texts.push(escape_line_start_marker(title_text));
                            }
                            if !artist_line.is_empty() {
                                expected_track_texts.push(artist_line);
                            }
                            assert!(matches!(
                                &children[0],
                                CreateComponentV2::Section { components: track_texts, .. }
                                    if track_texts.len() <= 3
                                        && track_texts.len() == expected_track_texts.len()
                                        && track_texts.iter().zip(expected_track_texts.iter()).all(
                                            |(child, expected)| matches!(
                                                child,
                                                CreateComponentV2::TextDisplay { content }
                                                    if content == expected
                                            )
                                        )
                            ));
                            let mut next_child = 1;
                            if !requester_line.is_empty() {
                                assert!(matches!(
                                    &children[next_child],
                                    CreateComponentV2::TextDisplay { content }
                                        if content == &requester_line
                                ));
                                next_child += 1;
                            }
                            assert_eq!(children.len(), next_child + 2);
                            assert!(matches!(
                                &children[next_child],
                                CreateComponentV2::Separator { .. }
                            ));
                            assert!(matches!(
                                &children[next_child + 1],
                                CreateComponentV2::ActionRow(_)
                            ));
                            assert_eq!(
                                children
                                    .iter()
                                    .filter(|child| matches!(
                                        child,
                                        CreateComponentV2::Separator { .. }
                                    ))
                                    .count(),
                                1
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn no_thumbnail_uses_the_same_separate_text_display_groups() {
        let current =
            request_with_details("Title", "Artist", 9, Some(Duration::from_secs(131)), None);
        let components = panel_components(&current, None, Some(UserKey::new(123)), None, None);
        let CreateComponentV2::Container {
            components: children,
            ..
        } = &components[0]
        else {
            panic!("panel should contain a container")
        };
        assert_eq!(children.len(), 6);
        let provider = provider_display_line(&current.provider_id, &current.metadata.uri);
        assert!(matches!(
            &children[0],
            CreateComponentV2::TextDisplay { content }
                if content == &provider
        ));
        assert!(matches!(
            &children[1],
            CreateComponentV2::TextDisplay { content }
                if content == "**[Title](https://www.youtube.com/watch?v=track9)**"
        ));
        assert!(matches!(
            &children[2],
            CreateComponentV2::TextDisplay { content }
                if content == "Artist　`2:11`"
        ));
        assert!(matches!(
            &children[3],
            CreateComponentV2::TextDisplay { content } if content == "-# Requested by <@123>"
        ));
        assert!(matches!(&children[4], CreateComponentV2::Separator { .. }));
        assert!(matches!(&children[5], CreateComponentV2::ActionRow(_)));
    }

    #[test]
    fn title_punctuation_is_not_escaped_and_artist_line_markers_are_protected() {
        for title in [
            "Jingle Bells (Remix)",
            "Vol. 2 - Take +1!",
            "Period. Hyphen - Plus + Exclamation!",
        ] {
            let current = request(title, "artist", 0);
            let payload = view(&GuildPlayerState::default(), current, 0);
            assert!(payload.contains(title));
            assert!(!payload.contains(r"\\("));
            assert!(!payload.contains(r"\\)"));
            assert!(!payload.contains(r"\\."));
            assert!(!payload.contains(r"\\-"));
            assert!(!payload.contains(r"\\+"));
            assert!(!payload.contains(r"\\!"));
        }

        for (artist, escaped) in [
            ("# heading", r"\\# heading"),
            ("- list", r"\\- list"),
            ("+ list", r"\\+ list"),
            ("> quote", r"\\> quote"),
            ("1. list", r"1\\. list"),
            ("12) list", r"12\\) list"),
            ("8) list", r"8\\) list"),
            ("-# subtext", r"\\-# subtext"),
        ] {
            let current = request("title", artist, 0);
            let payload = view(&GuildPlayerState::default(), current, 0);
            assert!(
                payload.contains(escaped),
                "artist marker was not protected: {artist}"
            );
        }

        assert_eq!(escape_markdown("a.b-c+d!(e)"), "a.b-c+d!(e)");
        assert_eq!(escape_line_start_marker("artist # - + !"), "artist # - + !");
        assert_eq!(escape_line_start_marker("3.14"), "3.14");
        assert_eq!(escape_line_start_marker("50 Cent"), "50 Cent");
        assert_eq!(escape_line_start_marker("1."), "1.");
        assert_eq!(escape_line_start_marker("1. list"), r"1\. list");
        assert_eq!(escape_line_start_marker("12) list"), r"12\) list");
    }

    #[test]
    fn escaped_long_url_stays_within_panel_text_limit() {
        let url = format!("https://www.youtube.com/{}", "(".repeat(800));
        let public_url = public_display_url(&url).expect("allowed display URL");
        assert!(escape_markdown_url(&public_url).chars().count() > MAX_DISPLAY_URL_CHARS);

        let now_playing = NowPlayingSnapshot {
            playback_id: PlaybackId::new(1),
            request_id: request("title", "artist", 0).request_id,
            provider_id: "test".into(),
            metadata: TrackMetadata::new("title", "artist", url, None, None),
            position: None,
            expected_end_unix_seconds: None,
        };
        let components = render_player_panel(&PlayerPanelView {
            now_playing: &now_playing,
            queue: None,
            requesters: &HashMap::new(),
            requested_by: None,
            requested_avatar: None,
            looping: false,
            shuffle: false,
            automix: false,
        });
        let payload = serde_json::to_string(&components).unwrap();

        assert!(component_count(&components) <= 40);
        assert!(component_text_len(&components) <= MAX_PANEL_TEXT_CHARS);
        assert!(!payload.contains("%28"));
    }

    #[test]
    fn unknown_track_parts_leave_no_empty_separators() {
        let metadata = TrackMetadata::new("", "", "https://example.com/track", None, None);
        assert_eq!(queue_track_line(1, &metadata, None), "-# 1.");
        assert_eq!(queue_track_line(2, &metadata, None), "-# 2.");
        let no_duration =
            TrackMetadata::new("title", "artist", "https://example.com/track", None, None);
        assert_eq!(
            queue_track_line(3, &no_duration, None),
            "-# 3. title — artist"
        );
        assert!(queue_text(None, &HashMap::new(), Some(1_800_000_000), false).is_none());
        assert!(artist_duration_text("", None).is_empty());
        assert!(requester_line_text(None, None).is_empty());
    }

    #[test]
    fn current_track_duration_uses_inline_code_without_a_leading_zero_on_minutes() {
        assert_eq!(
            artist_duration_text("Artist", Some(Duration::from_secs(9))),
            "Artist　`0:09`"
        );
        assert_eq!(
            artist_duration_text("Artist", Some(Duration::from_secs(131))),
            "Artist　`2:11`"
        );
        assert_eq!(
            artist_duration_text("Artist", Some(Duration::from_secs(3661))),
            "Artist　`1:01:01`"
        );
        assert_eq!(artist_duration_text("Artist", None), "Artist");
        assert_eq!(
            artist_duration_text("Artist ・ live", Some(Duration::from_secs(131))),
            "Artist ・ live　`2:11`"
        );
        assert_eq!(
            artist_duration_text("", Some(Duration::from_secs(9))),
            "`0:09`"
        );
        assert_eq!(artist_duration_text("", None), "");
    }

    #[test]
    fn loop_shuffle_and_automix_buttons_reflect_enabled_styles() {
        let payload = serde_json::to_value(player_action_row(true, false, true)).unwrap();
        let buttons = payload["components"].as_array().unwrap();
        assert_eq!(buttons[1]["style"], 3);
        assert_eq!(buttons[2]["style"], 2);
        assert_eq!(buttons[3]["style"], 3);
    }

    #[test]
    fn panel_send_edit_and_idle_messages_disable_allowed_mentions() {
        let current = request("title", "artist", 0);
        let now_playing = NowPlayingSnapshot {
            playback_id: PlaybackId::new(1),
            request_id: current.request_id,
            provider_id: current.provider_id,
            metadata: current.metadata,
            position: None,
            expected_end_unix_seconds: None,
        };
        let components = render_player_panel(&PlayerPanelView {
            now_playing: &now_playing,
            queue: None,
            requesters: &HashMap::new(),
            requested_by: None,
            requested_avatar: None,
            looping: false,
            shuffle: false,
            automix: false,
        });
        let payloads = [
            serde_json::to_value(player_panel_followup(components.clone())).unwrap(),
            serde_json::to_value(player_panel_message(components.clone())).unwrap(),
            serde_json::to_value(player_panel_edit(components)).unwrap(),
            serde_json::to_value(player_panel_idle_edit()).unwrap(),
        ];
        for payload in payloads {
            assert!(
                payload["allowed_mentions"]["parse"]
                    .as_array()
                    .is_some_and(Vec::is_empty)
            );
            assert!(
                payload["allowed_mentions"]["users"]
                    .as_array()
                    .is_some_and(Vec::is_empty)
            );
            assert!(
                payload["allowed_mentions"]["roles"]
                    .as_array()
                    .is_some_and(Vec::is_empty)
            );
        }
        let old_style =
            serde_json::to_value(EditMessage::new().allowed_mentions(CreateAllowedMentions::new()))
                .unwrap();
        assert!(
            old_style["allowed_mentions"]["parse"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn pure_reply_and_edit_decisions_cover_every_case() {
        assert_eq!(
            play_reply_visibility(false),
            PlayReplyVisibility::PublicPanel
        );
        assert_eq!(
            play_reply_visibility(true),
            PlayReplyVisibility::PrivateReply
        );
        assert_eq!(edit_or_repost(false, true, false), PanelEditDecision::Edit);
        assert_eq!(edit_or_repost(true, true, true), PanelEditDecision::Edit);
        assert_eq!(edit_or_repost(true, true, false), PanelEditDecision::Repost);
        assert_eq!(edit_or_repost(true, false, false), PanelEditDecision::Edit);
        let first_id = request("first", "artist", 90).request_id;
        let second_id = request("second", "artist", 91).request_id;
        assert!(!track_changed(Some(first_id), first_id));
        assert!(track_changed(Some(first_id), second_id));
        assert!(track_changed(None, second_id));
        assert_eq!(
            panel_http_failure_action(Some(404), true),
            PanelHttpFailureAction::RepostOnce
        );
        assert_eq!(
            panel_http_failure_action(Some(429), false),
            PanelHttpFailureAction::Retry
        );
        assert_eq!(
            panel_http_failure_action(Some(403), false),
            PanelHttpFailureAction::Drop
        );
        assert_eq!(
            panel_http_failure_action(None, false),
            PanelHttpFailureAction::Retry
        );
        assert!(repost_failure_should_edit_old_panel(
            false,
            PanelHttpFailureAction::Drop
        ));
        assert!(!repost_failure_should_edit_old_panel(
            true,
            PanelHttpFailureAction::Drop
        ));
        assert!(!repost_failure_should_edit_old_panel(
            false,
            PanelHttpFailureAction::Retry
        ));
    }

    #[tokio::test]
    async fn racing_publications_register_one_panel() {
        let registry = Arc::new(PlayerPanelRegistry::default());
        let guild_id = GuildKey::new(71);
        let mut tasks = Vec::new();
        for index in 0..2 {
            let registry = registry.clone();
            tasks.push(tokio::spawn(async move {
                let _guard = registry.lock(guild_id).await;
                if registry.contains(guild_id) {
                    return false;
                }
                let registered = registry.register_if_absent(
                    guild_id,
                    PlayerPanelEntry {
                        channel_id: ChannelId::new(10),
                        message_id: MessageId::new(index + 20),
                        request_id: None,
                        last_payload: String::new(),
                        generation: 0,
                        history_session_id: None,
                    },
                );
                registered.is_some()
            }));
        }
        let published = futures::future::join_all(tasks)
            .await
            .into_iter()
            .filter(|result| result.as_ref().is_ok_and(|published| *published))
            .count();

        assert_eq!(published, 1);
        assert!(registry.contains(guild_id));
    }

    #[tokio::test]
    async fn disconnect_during_publication_prevents_orphan_registration() {
        let registry = PlayerPanelRegistry::default();
        let guild_id = GuildKey::new(72);
        let publication_epoch = registry.epoch(guild_id);

        registry.disconnect_epoch(guild_id);

        assert!(!publication_is_current(
            publication_epoch,
            registry.epoch(guild_id),
            true,
        ));
        assert!(!registry.contains(guild_id));
    }

    #[tokio::test]
    async fn idle_panel_is_separate_and_removed_after_live_registration() {
        let registry = PlayerPanelRegistry::default();
        let guild_id = GuildKey::new(73);
        let idle = IdlePlayerPanel {
            channel_id: ChannelId::new(10),
            message_id: MessageId::new(30),
            session_ended: false,
            history_session_id: None,
            render_key: String::new(),
            history_link_rejected: false,
        };
        registry.set_idle(guild_id, idle.clone());

        assert!(!registry.contains(guild_id));
        assert_eq!(registry.idle(guild_id), Some(idle.clone()));
        let _guard = registry.lock(guild_id).await;
        assert!(
            registry
                .register_if_absent(
                    guild_id,
                    PlayerPanelEntry {
                        channel_id: ChannelId::new(10),
                        message_id: MessageId::new(31),
                        request_id: None,
                        last_payload: String::new(),
                        generation: 0,
                        history_session_id: None,
                    },
                )
                .is_some()
        );
        assert_eq!(registry.remove_idle(guild_id), Some(idle));
        assert!(registry.contains(guild_id));
        assert_eq!(registry.idle(guild_id), None);
    }

    #[test]
    fn idle_panel_is_kept_only_when_its_history_session_ended() {
        let active = IdlePlayerPanel {
            channel_id: ChannelId::new(10),
            message_id: MessageId::new(30),
            session_ended: false,
            history_session_id: None,
            render_key: String::new(),
            history_link_rejected: false,
        };
        let ended = IdlePlayerPanel {
            session_ended: true,
            ..active.clone()
        };
        assert!(idle_panel_should_delete_on_play(&active, false));
        assert!(!idle_panel_should_delete_on_play(&active, true));
        assert!(!idle_panel_should_delete_on_play(&ended, false));
    }

    #[tokio::test]
    async fn lagged_history_refresh_can_enumerate_every_idle_card() {
        let registry = PlayerPanelRegistry::default();
        let first = GuildKey::new(74);
        let second = GuildKey::new(75);
        let panel = |message_id| IdlePlayerPanel {
            channel_id: ChannelId::new(10),
            message_id: MessageId::new(message_id),
            session_ended: false,
            history_session_id: None,
            render_key: String::new(),
            history_link_rejected: false,
        };
        registry.set_idle(first, panel(40));
        registry.set_idle(second, panel(41));
        let mut guilds = registry.idle_guild_ids();
        guilds.sort_by_key(|guild_id| guild_id.get());
        assert_eq!(guilds, vec![first, second]);
    }
}
