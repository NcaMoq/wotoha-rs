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

use crate::avatar_emoji::{AvatarEmoji, parse_avatar_emoji_name};

const WOTOHA_INVITE_URL: &str =
    "https://discord.com/oauth2/authorize?client_id=1238488423208063107";
const MAX_PANEL_TEXT_CHARS: usize = 4_000;
const MAX_DISPLAY_URL_CHARS: usize = 2_048;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct LatestAddition {
    pub request_id: TrackRequestId,
    pub requested_by: UserKey,
    pub title: String,
}

pub(crate) fn live_latest_addition(
    addition: Option<&LatestAddition>,
    current_request_id: TrackRequestId,
    queue: Option<&QueuePreview>,
) -> Option<LatestAddition> {
    let addition = addition?;
    if addition.request_id == current_request_id {
        return None;
    }
    queue?
        .upcoming()
        .iter()
        .any(|track| track.request_id == addition.request_id)
        .then(|| addition.clone())
}

#[derive(Clone, Debug)]
pub(crate) struct PlayerPanelEntry {
    pub channel_id: ChannelId,
    pub message_id: MessageId,
    pub request_id: Option<TrackRequestId>,
    pub latest_addition: Option<LatestAddition>,
    pub last_payload: String,
    pub generation: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct IdlePlayerPanel {
    pub channel_id: ChannelId,
    pub message_id: MessageId,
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

    #[cfg(test)]
    pub fn idle(&self, guild_id: GuildKey) -> Option<IdlePlayerPanel> {
        self.idle_entries.get(&guild_id).map(|entry| *entry)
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
    pub latest_addition: Option<&'a LatestAddition>,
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
        view.queue.is_none_or(|queue| queue.total_queued() == 0),
        view.looping,
        view.shuffle,
        view.automix,
    )
}

fn last_resort_panel_components(
    queue_empty: bool,
    looping: bool,
    shuffle: bool,
    automix: bool,
) -> Vec<CreateComponentV2> {
    let queue = if queue_empty {
        "次に再生\nキューは空です".to_owned()
    } else {
        "次に再生".to_owned()
    };
    vec![CreateComponentV2::container_with_accent(
        vec![
            CreateComponentV2::text_display("再生中"),
            CreateComponentV2::separator(true, 1),
            CreateComponentV2::text_display(queue),
            player_action_row(looping, shuffle, automix),
        ],
        COLOR_INFO,
    )]
}

fn render_player_panel_with_title_link(
    view: &PlayerPanelView<'_>,
    include_title_link: bool,
) -> Vec<CreateComponentV2> {
    let metadata = &view.now_playing.metadata;
    let title = display_text(&metadata.title, 120);
    let artist = display_text(&metadata.author, 80);
    let provider =
        provider_display_line(view.now_playing.provider_id.as_ref(), metadata.uri.as_ref());
    let escaped_url = include_title_link
        .then(|| public_display_url(metadata.uri.as_ref()))
        .flatten()
        .map(|uri| escape_markdown_url(&uri))
        .filter(|uri| uri.chars().count() <= MAX_DISPLAY_URL_CHARS);
    let title_text = (!title.is_empty()).then(|| match escaped_url {
        Some(uri) => {
            format!("**[{}]({})**", escape_markdown(&title), uri)
        }
        _ => format!("**{}**", escape_markdown(&title)),
    });
    let mut track_text = vec![CreateComponentV2::text_display(provider.clone())];
    if let Some(title_text) = title_text.as_ref() {
        track_text.push(CreateComponentV2::text_display(title_text.clone()));
    }
    if !artist.is_empty() {
        track_text.push(CreateComponentV2::text_display(escape_line_start_marker(
            &escape_markdown(&artist),
        )));
    }
    let track_section = if let Some(thumbnail_url) = metadata
        .thumbnail_url
        .as_deref()
        .and_then(safe_thumbnail_url)
    {
        CreateComponentV2::section(
            track_text,
            CreateSectionAccessory::thumbnail(thumbnail_url, (!title.is_empty()).then_some(title)),
        )
    } else {
        let mut track_lines = vec![provider];
        if let Some(title_text) = title_text {
            track_lines.push(escape_line_start_marker(&title_text));
        }
        if !artist.is_empty() {
            track_lines.push(escape_line_start_marker(&escape_markdown(&artist)));
        }
        CreateComponentV2::text_display(track_lines.join("\n"))
    };

    let timeline = timeline_text(
        metadata.duration,
        view.now_playing.expected_end_unix_seconds,
        view.requested_by,
        view.requested_avatar,
    );
    let queue = queue_text(view.queue, view.requesters);
    let addition = latest_addition_text(view.latest_addition);
    let mut components = vec![track_section];
    if !timeline.is_empty() {
        components.push(CreateComponentV2::text_display(timeline));
    }
    components.push(CreateComponentV2::separator(true, 1));
    components.push(CreateComponentV2::text_display(queue));
    if let Some(addition) = addition {
        components.push(CreateComponentV2::text_display(addition));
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

fn timeline_text(
    duration: Option<Duration>,
    expected_end_unix_seconds: Option<i64>,
    requested_by: Option<UserKey>,
    requested_avatar: Option<&AvatarEmoji>,
) -> String {
    let mut parts = Vec::with_capacity(3);
    if let Some(duration) = duration {
        parts.push(format_duration(duration));
    }
    if let Some(end) = expected_end_unix_seconds {
        parts.push(format!("<t:{end}:R>"));
    }
    if let Some(user) = requested_by {
        let avatar = requested_avatar
            .filter(|emoji| parse_avatar_emoji_name(&emoji.name).is_some())
            .map(|emoji| format!("<:{}:{}> ", emoji.name, emoji.id))
            .unwrap_or_default();
        parts.push(format!("{avatar}Requested by <@{}>", user.get()));
    }
    parts.join(" ・ ")
}

fn queue_text(
    queue: Option<&QueuePreview>,
    requesters: &HashMap<TrackRequestId, UserKey>,
) -> String {
    let heading = "次に再生";
    let Some(queue) = queue.filter(|queue| queue.total_queued() > 0) else {
        return format!("{heading}\nキューは空です");
    };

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
        lines.push(format!("…ほか{}曲", queue.total_queued() - 5));
    }
    format!("{heading}\n{}", lines.join("\n"))
}

fn latest_addition_text(addition: Option<&LatestAddition>) -> Option<String> {
    let addition = addition?;
    let title = display_text(&addition.title, 80);
    if title.is_empty() {
        return None;
    }
    let title = escape_markdown(&title);
    Some(format!(
        "-# ＋ {title} を <@{}> が追加",
        addition.requested_by.get(),
    ))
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
    let mut line = format!("{index}.");
    if !parts.is_empty() {
        line.push(' ');
        line.push_str(&parts.join(" — "));
    }
    if let Some(duration) = metadata.duration {
        line.push('　');
        line.push_str(&format_duration(duration));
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

fn format_duration(duration: Duration) -> String {
    let seconds = duration.as_secs();
    let minutes = seconds / 60;
    let remainder = seconds % 60;
    if minutes >= 60 {
        format!("{}:{:02}:{remainder:02}", minutes / 60, minutes % 60)
    } else {
        format!("{minutes:02}:{remainder:02}")
    }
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
    let numbered_marker_len = (digit_count > 0
        && bytes
            .get(digit_count..digit_count + 2)
            .is_some_and(|marker| matches!(marker, [b'.' | b')', b' '])))
    .then_some(digit_count + 1);
    let marker_len = if text.starts_with("-#") {
        Some(1)
    } else if let Some(numbered_marker_len) = numbered_marker_len {
        Some(numbered_marker_len)
    } else if matches!(text.chars().next(), Some('#' | '-' | '+' | '>')) {
        Some(1)
    } else {
        None
    };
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
        "discord" => "添付ファイル",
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
                None,
                Some(Duration::from_secs(213)),
            ),
        )
    }

    fn view(state: &GuildPlayerState, current: TrackRequest, queue_limit: usize) -> String {
        NowPlayingSnapshot {
            playback_id: wotoha_contracts::PlaybackId::new(1),
            request_id: current.request_id,
            provider_id: current.provider_id,
            metadata: current.metadata,
            position: None,
            expected_end_unix_seconds: Some(1_800_000_000),
        }
        .pipe(|now_playing| {
            let queue = state.queue_preview(queue_limit);
            let rendered = render_player_panel(&PlayerPanelView {
                now_playing: &now_playing,
                queue: Some(&queue),
                requesters: &HashMap::new(),
                requested_by: Some(UserKey::new(123)),
                requested_avatar: None,
                latest_addition: None,
                looping: false,
                shuffle: false,
                automix: false,
            });
            serde_json::to_string(&rendered).expect("panel renders")
        })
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
    fn renders_empty_queue_and_timeline_parts_without_empty_separators() {
        let current = request("title", "artist", 0);
        let state = GuildPlayerState::default();
        let output = view(&state, current.clone(), 5);
        assert!(output.contains("次に再生\\nキューは空です"));
        assert!(output.contains("03:33 ・ <t:1800000000:R> ・ Requested by <@123>"));
        assert_no_removed_queue_counts(&output);

        let snapshot = NowPlayingSnapshot {
            playback_id: PlaybackId::new(1),
            request_id: current.request_id,
            provider_id: current.provider_id,
            metadata: TrackMetadata::new("title", "artist", "https://example.com/a", None, None),
            position: None,
            expected_end_unix_seconds: None,
        };
        let rendered = render_player_panel(&PlayerPanelView {
            now_playing: &snapshot,
            queue: None,
            requesters: &HashMap::new(),
            requested_by: None,
            requested_avatar: None,
            latest_addition: None,
            looping: false,
            shuffle: false,
            automix: false,
        });
        let payload = serde_json::to_string(&rendered).unwrap();
        assert!(payload.contains("キューは空です"));
        assert!(!payload.contains(" ・ "));
        assert_no_removed_queue_counts(&payload);
    }

    #[test]
    fn attachment_sources_have_a_private_non_linked_label_without_provider_emoji() {
        let signed =
            "https://cdn.discordapp.com/attachments/1/2/private.mp3?ex=ffffffff&hm=private";
        let line = provider_display_line("discord", signed);
        assert_eq!(line, "**添付ファイル**");
        assert!(!line.contains("cdn.discordapp.com"));
        assert!(!line.contains("<:"));

        let current = TrackRequest::new(
            "discord",
            "discord:attachment:2",
            signed,
            "https://cdn.discordapp.com/attachments/1/2/private.mp3",
            signed,
            PreparedSource::http(signed, Vec::new(), None, None),
            TrackMetadata::new("private", "", signed, None, None),
        );
        let payload = view(&GuildPlayerState::default(), current, 0);
        assert!(payload.contains("添付ファイル"));
        assert!(!payload.contains("cdn.discordapp.com"));
        assert!(!payload.contains("hm=private"));
    }

    #[test]
    fn last_resort_panel_reports_empty_state_without_counts() {
        let empty = serde_json::to_string(&last_resort_panel_components(true, false, false, false))
            .unwrap();
        let queued =
            serde_json::to_string(&last_resort_panel_components(false, false, false, false))
                .unwrap();

        assert!(empty.contains("次に再生\\nキューは空です"));
        assert!(queued.contains("次に再生"));
        assert!(!queued.contains("キューは空です"));
        assert_no_removed_queue_counts(&empty);
        assert_no_removed_queue_counts(&queued);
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
    fn renders_one_to_five_queue_tracks_and_keeps_latest_addition_until_queued() {
        for count in 1..=5 {
            let current = request("current", "artist", 0);
            let mut state = GuildPlayerState::default();
            state.enqueue(current.clone());
            let mut last = None;
            for index in 1..=count {
                let queued = request(&format!("queued {index}"), "artist", index);
                state.enqueue(queued.clone());
                last = Some(queued.request_id);
            }
            let queue = state.queue_preview(5);
            let now_playing = NowPlayingSnapshot {
                playback_id: PlaybackId::new(1),
                request_id: current.request_id,
                provider_id: current.provider_id,
                metadata: current.metadata,
                position: None,
                expected_end_unix_seconds: None,
            };
            let addition = LatestAddition {
                request_id: last.unwrap(),
                requested_by: UserKey::new(456),
                title: format!("queued {count}"),
            };
            let payload = serde_json::to_string(&render_player_panel(&PlayerPanelView {
                now_playing: &now_playing,
                queue: Some(&queue),
                requesters: &HashMap::new(),
                requested_by: Some(UserKey::new(123)),
                requested_avatar: None,
                latest_addition: Some(&addition),
                looping: false,
                shuffle: false,
                automix: false,
            }))
            .unwrap();
            assert!(payload.contains(&format!("queued {count}")));
            assert!(payload.contains("を <@456> が追加"));
            assert_no_removed_queue_counts(&payload);
        }
    }

    #[test]
    fn latest_addition_drops_when_its_track_starts_or_leaves_the_queue() {
        let current = request("current", "artist", 0);
        let addition_request = request("queued", "artist", 1);
        let addition = LatestAddition {
            request_id: addition_request.request_id,
            requested_by: UserKey::new(456),
            title: "queued".to_owned(),
        };
        let mut state = GuildPlayerState::default();
        state.enqueue(current.clone());
        state.enqueue(addition_request.clone());

        assert_eq!(
            live_latest_addition(
                Some(&addition),
                current.request_id,
                Some(&state.queue_preview(5)),
            ),
            Some(addition.clone())
        );
        assert_eq!(
            live_latest_addition(
                Some(&addition),
                addition_request.request_id,
                Some(&state.queue_preview(5)),
            ),
            None
        );

        let mut removed_state = GuildPlayerState::default();
        removed_state.enqueue(current.clone());
        assert_eq!(
            live_latest_addition(
                Some(&addition),
                current.request_id,
                Some(&removed_state.queue_preview(5)),
            ),
            None
        );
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
                latest_addition: None,
                looping: false,
                shuffle: true,
                automix: true,
            }))
            .unwrap();
            assert!(payload.contains(&format!("…ほか{}曲", count - 5)));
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
            latest_addition: None,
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
    fn timeline_shows_optional_requester_avatar() {
        let without = timeline_text(
            Some(Duration::from_secs(229)),
            Some(1_800_000_000),
            Some(UserKey::new(123)),
            None,
        );
        assert_eq!(without, "03:49 ・ <t:1800000000:R> ・ Requested by <@123>");

        let emoji = AvatarEmoji {
            name: "u_123_abcdef01".to_owned(),
            id: 456,
        };
        let with = timeline_text(
            Some(Duration::from_secs(229)),
            Some(1_800_000_000),
            Some(UserKey::new(123)),
            Some(&emoji),
        );
        assert_eq!(
            with,
            "03:49 ・ <t:1800000000:R> ・ <:u_123_abcdef01:456> Requested by <@123>"
        );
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
            ("1. list", r"\\1. list"),
            ("12. list", r"\\12. list"),
            ("8) list", r"\\8) list"),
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
            latest_addition: None,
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
        let addition = LatestAddition {
            request_id: request("current", "artist", 0).request_id,
            requested_by: UserKey::new(123),
            title: "  \n  ".to_owned(),
        };

        assert_eq!(queue_track_line(1, &metadata, None), "1.");
        assert!(timeline_text(None, None, None, None).is_empty());
        assert!(latest_addition_text(Some(&addition)).is_none());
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
            latest_addition: None,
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
                        latest_addition: None,
                        last_payload: String::new(),
                        generation: 0,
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
        };
        registry.set_idle(guild_id, idle);

        assert!(!registry.contains(guild_id));
        assert_eq!(registry.idle(guild_id), Some(idle));
        let _guard = registry.lock(guild_id).await;
        assert!(
            registry
                .register_if_absent(
                    guild_id,
                    PlayerPanelEntry {
                        channel_id: ChannelId::new(10),
                        message_id: MessageId::new(31),
                        request_id: None,
                        latest_addition: None,
                        last_payload: String::new(),
                        generation: 0,
                    },
                )
                .is_some()
        );
        assert_eq!(registry.remove_idle(guild_id), Some(idle));
        assert!(registry.contains(guild_id));
        assert_eq!(registry.idle(guild_id), None);
    }

    trait Pipe: Sized {
        fn pipe<T>(self, function: impl FnOnce(Self) -> T) -> T {
            function(self)
        }
    }
    impl<T> Pipe for T {}
}
