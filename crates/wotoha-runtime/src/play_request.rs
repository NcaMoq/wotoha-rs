use serenity::all::CommandType;
use wotoha_core::{
    attachment::{DiscordAttachment, is_playable_attachment, with_attachment_title},
    url::{is_allowed_source_url, is_allowed_track_url},
};

pub(crate) const MESSAGE_PLAY_COMMAND_NAME: &str = "音葉で再生";
pub(crate) const MAX_MESSAGE_ATTACHMENTS: usize = 10;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PlaySource {
    pub url: String,
    pub is_attachment: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DirectPlayInputError {
    ChooseOne,
    UnsupportedUrl,
    UnsupportedFile,
    ExpiredAttachment,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct AttachmentInput<'a> {
    pub url: &'a str,
    pub filename: &'a str,
    pub title: Option<&'a str>,
    pub content_type: Option<&'a str>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AttachmentInputError {
    Unsupported,
    Expired,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct MessagePlaySelection {
    pub sources: Vec<PlaySource>,
    pub attachment_count: usize,
    pub playable_attachment_count: usize,
    pub failed_count: usize,
    pub expired_count: usize,
    pub omitted_count: usize,
}

pub(crate) fn choose_direct_play_source(
    url: Option<&str>,
    file: Option<AttachmentInput<'_>>,
    now_unix_seconds: u64,
) -> Result<PlaySource, DirectPlayInputError> {
    let url = url.map(str::trim).filter(|url| !url.is_empty());
    match (url, file) {
        (Some(_), Some(_)) | (None, None) => Err(DirectPlayInputError::ChooseOne),
        (Some(url), None) => {
            if !is_allowed_source_url(url) {
                return Err(DirectPlayInputError::UnsupportedUrl);
            }
            let Some(attachment) = DiscordAttachment::parse(url) else {
                return Ok(PlaySource {
                    url: url.to_owned(),
                    is_attachment: false,
                });
            };
            if !is_playable_attachment(&attachment.file_name, None) {
                return Err(DirectPlayInputError::UnsupportedFile);
            }
            if attachment.is_expired_at(now_unix_seconds) {
                return Err(DirectPlayInputError::ExpiredAttachment);
            }
            Ok(PlaySource {
                url: url.to_owned(),
                is_attachment: true,
            })
        }
        (None, Some(file)) => match attachment_source(file, now_unix_seconds) {
            Ok(source) => Ok(source),
            Err(AttachmentInputError::Unsupported) => Err(DirectPlayInputError::UnsupportedFile),
            Err(AttachmentInputError::Expired) => Err(DirectPlayInputError::ExpiredAttachment),
        },
    }
}

pub(crate) fn select_message_sources(
    attachments: &[AttachmentInput<'_>],
    text_candidates: &[&str],
    now_unix_seconds: u64,
) -> MessagePlaySelection {
    let mut selection = MessagePlaySelection {
        attachment_count: attachments.len(),
        ..MessagePlaySelection::default()
    };
    let playable = attachments
        .iter()
        .copied()
        .filter(|attachment| {
            is_playable_attachment(attachment.filename, attachment.content_type)
                && DiscordAttachment::parse(attachment.url).is_some()
        })
        .collect::<Vec<_>>();
    selection.playable_attachment_count = playable.len();
    if !playable.is_empty() {
        selection.omitted_count = playable.len().saturating_sub(MAX_MESSAGE_ATTACHMENTS);
        for attachment in playable.into_iter().take(MAX_MESSAGE_ATTACHMENTS) {
            match attachment_source(attachment, now_unix_seconds) {
                Ok(source) => selection.sources.push(source),
                Err(AttachmentInputError::Expired) => {
                    selection.failed_count += 1;
                    selection.expired_count += 1;
                }
                Err(AttachmentInputError::Unsupported) => selection.failed_count += 1,
            }
        }
        return selection;
    }

    if let Some(url) = first_supported_track_url(text_candidates) {
        selection.sources.push(PlaySource {
            url,
            is_attachment: false,
        });
    }
    selection
}

pub(crate) fn select_message_payload(
    primary_attachments: &[AttachmentInput<'_>],
    primary_text: &str,
    snapshot_attachments: &[AttachmentInput<'_>],
    snapshot_texts: &[&str],
    now_unix_seconds: u64,
) -> MessagePlaySelection {
    let (attachments, texts) = if primary_attachments.is_empty() {
        let mut texts = Vec::with_capacity(snapshot_texts.len() + 1);
        texts.push(primary_text);
        texts.extend_from_slice(snapshot_texts);
        (snapshot_attachments, texts)
    } else {
        (primary_attachments, vec![primary_text])
    };
    select_message_sources(attachments, &texts, now_unix_seconds)
}

fn attachment_source(
    attachment: AttachmentInput<'_>,
    now_unix_seconds: u64,
) -> Result<PlaySource, AttachmentInputError> {
    if !is_playable_attachment(attachment.filename, attachment.content_type) {
        return Err(AttachmentInputError::Unsupported);
    }
    let parsed =
        DiscordAttachment::parse(attachment.url).ok_or(AttachmentInputError::Unsupported)?;
    if parsed.is_expired_at(now_unix_seconds) {
        return Err(AttachmentInputError::Expired);
    }
    let title = attachment
        .title
        .filter(|title| !title.trim().is_empty())
        .unwrap_or(attachment.filename);
    let url =
        with_attachment_title(attachment.url, title).ok_or(AttachmentInputError::Unsupported)?;
    Ok(PlaySource {
        url,
        is_attachment: true,
    })
}

fn first_supported_track_url(text_candidates: &[&str]) -> Option<String> {
    text_candidates.iter().find_map(|text| {
        text.match_indices("https://").find_map(|(start, _)| {
            let candidate = text[start..].split_whitespace().next()?.trim_end_matches([
                '>', ')', ']', '}', ',', '.', '!', '?', ';', ':', '。', '、', '！', '？', '」',
                '』', '”', '’', '"', '\'',
            ]);
            is_allowed_track_url(candidate).then(|| candidate.to_owned())
        })
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum KnownCommand {
    Play,
    MessagePlay,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ExistingCommandShape {
    pub id: u64,
    pub name: String,
    pub kind: CommandType,
    pub definition_matches: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CommandSyncAction {
    Create(KnownCommand),
    Edit(KnownCommand, u64),
}

pub(crate) fn command_sync_plan(current: &[ExistingCommandShape]) -> Vec<CommandSyncAction> {
    [
        (KnownCommand::Play, "play", CommandType::ChatInput),
        (
            KnownCommand::MessagePlay,
            MESSAGE_PLAY_COMMAND_NAME,
            CommandType::Message,
        ),
    ]
    .into_iter()
    .filter_map(|(known, name, kind)| {
        let existing = current
            .iter()
            .find(|command| command.name == name && command.kind == kind);
        match existing {
            None => Some(CommandSyncAction::Create(known)),
            Some(command) if !command.definition_matches => {
                Some(CommandSyncAction::Edit(known, command.id))
            }
            Some(_) => None,
        }
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        AttachmentInput, CommandSyncAction, DirectPlayInputError, ExistingCommandShape,
        KnownCommand, MAX_MESSAGE_ATTACHMENTS, MESSAGE_PLAY_COMMAND_NAME,
        choose_direct_play_source, command_sync_plan, select_message_payload,
        select_message_sources,
    };
    use serenity::all::CommandType;

    const TRACK: &str = "https://youtu.be/dQw4w9WgXcQ";

    fn attachment(filename: &str) -> AttachmentInput<'_> {
        AttachmentInput {
            url: "https://cdn.discordapp.com/attachments/1/2/song.mp3?ex=ffffffff&is=1&hm=secret",
            filename,
            title: None,
            content_type: Some("audio/mpeg"),
        }
    }

    #[test]
    fn slash_requires_exactly_one_source_and_accepts_track_or_playable_attachment() {
        assert_eq!(
            choose_direct_play_source(None, None, 0),
            Err(DirectPlayInputError::ChooseOne)
        );
        assert_eq!(
            choose_direct_play_source(Some(TRACK), Some(attachment("song.mp3")), 0),
            Err(DirectPlayInputError::ChooseOne)
        );
        assert_eq!(
            choose_direct_play_source(Some(TRACK), None, 0).unwrap().url,
            TRACK
        );
        assert!(
            choose_direct_play_source(None, Some(attachment("song.mp3")), 0)
                .unwrap()
                .is_attachment
        );
        assert_eq!(
            choose_direct_play_source(None, Some(attachment("photo.png")), 0),
            Err(DirectPlayInputError::UnsupportedFile)
        );
        assert_eq!(
            choose_direct_play_source(
                None,
                Some(AttachmentInput {
                    url: "https://cdn.discordapp.com/attachments/1/2/song.mp3?ex=ffffffff",
                    filename: "song.mp3",
                    title: None,
                    content_type: Some("image/png"),
                }),
                0,
            ),
            Err(DirectPlayInputError::UnsupportedFile)
        );
    }

    #[test]
    fn attachment_order_limit_and_title_are_preserved() {
        let urls = (0..12)
            .map(|index| {
                format!(
                    "https://cdn.discordapp.com/attachments/1/{}/track{}.mp3?ex=ffffffff&hm=private",
                    index + 2,
                    index
                )
            })
            .collect::<Vec<_>>();
        let inputs = urls
            .iter()
            .enumerate()
            .map(|(index, url)| AttachmentInput {
                url,
                filename: "track.mp3",
                title: Some(if index == 0 {
                    "夜の曲.mp3"
                } else {
                    "track.mp3"
                }),
                content_type: Some("audio/mpeg"),
            })
            .collect::<Vec<_>>();
        let selected = select_message_sources(&inputs, &[], 0);
        assert_eq!(selected.sources.len(), MAX_MESSAGE_ATTACHMENTS);
        assert_eq!(selected.playable_attachment_count, 12);
        assert_eq!(selected.omitted_count, 2);
        assert!(
            selected.sources[0]
                .url
                .contains("title=%E5%A4%9C%E3%81%AE%E6%9B%B2")
        );
        assert!(selected.sources[0].is_attachment);
        assert!(selected.sources[0].url.contains("hm=private"));
    }

    #[test]
    fn message_falls_back_to_first_supported_track_url_only_when_no_attachment_is_playable() {
        let selected = select_message_sources(
            &[attachment("photo.png")],
            &[
                "not a URL https://unsupported.example/song",
                "Listen here: <https://youtu.be/dQw4w9WgXcQ>.",
                "https://soundcloud.com/artist/track",
            ],
            0,
        );
        assert_eq!(selected.sources.len(), 1);
        assert_eq!(selected.sources[0].url, TRACK);
        assert_eq!(selected.playable_attachment_count, 0);
        assert!(!selected.sources[0].is_attachment);

        let japanese_punctuation =
            select_message_sources(&[], &["音源: https://youtu.be/dQw4w9WgXcQ。"], 0);
        assert_eq!(japanese_punctuation.sources[0].url, TRACK);
    }

    #[test]
    fn forwarded_payload_uses_snapshot_attachments_and_text_when_original_has_none() {
        let forwarded_attachment = AttachmentInput {
            url: "https://cdn.discordapp.com/attachments/1/2/forwarded.opus?ex=ffffffff",
            filename: "forwarded.opus",
            title: Some("forwarded voice note.opus"),
            content_type: Some("audio/ogg"),
        };
        let selected = select_message_payload(
            &[],
            "forwarded wrapper",
            &[forwarded_attachment],
            &["original text"],
            0,
        );
        assert_eq!(selected.sources.len(), 1);
        assert!(selected.sources[0].is_attachment);
        assert!(
            selected.sources[0]
                .url
                .contains("title=forwarded+voice+note")
        );

        let url_only = select_message_payload(
            &[],
            "forwarded wrapper",
            &[],
            &["first https://youtu.be/dQw4w9WgXcQ, then more text"],
            0,
        );
        assert_eq!(url_only.sources[0].url, TRACK);
    }

    #[test]
    fn expired_attachments_are_counted_as_failed_before_joining() {
        let input = AttachmentInput {
            url: "https://cdn.discordapp.com/attachments/1/2/song.mp3?ex=1&hm=secret",
            filename: "song.mp3",
            title: None,
            content_type: Some("audio/mpeg"),
        };
        assert_eq!(
            choose_direct_play_source(None, Some(input), 2),
            Err(DirectPlayInputError::ExpiredAttachment)
        );
        let selected = select_message_sources(&[input], &[TRACK], 2);
        assert_eq!(selected.sources.len(), 0);
        assert_eq!(selected.failed_count, 1);
        assert_eq!(selected.expired_count, 1);
    }

    #[test]
    fn command_sync_is_by_type_and_name_and_leaves_unknown_commands_alone() {
        let matching_play = ExistingCommandShape {
            id: 11,
            name: "play".into(),
            kind: CommandType::ChatInput,
            definition_matches: true,
        };
        let outdated_menu = ExistingCommandShape {
            id: 12,
            name: MESSAGE_PLAY_COMMAND_NAME.into(),
            kind: CommandType::Message,
            definition_matches: false,
        };
        let unknown = ExistingCommandShape {
            id: 13,
            name: "unknown".into(),
            kind: CommandType::ChatInput,
            definition_matches: false,
        };
        assert_eq!(
            command_sync_plan(&[matching_play.clone(), outdated_menu, unknown]),
            vec![CommandSyncAction::Edit(KnownCommand::MessagePlay, 12)]
        );
        let matching_menu = ExistingCommandShape {
            id: 15,
            name: MESSAGE_PLAY_COMMAND_NAME.into(),
            kind: CommandType::Message,
            definition_matches: true,
        };
        assert!(command_sync_plan(&[matching_play.clone(), matching_menu]).is_empty());
        let outdated_play = ExistingCommandShape {
            id: 16,
            definition_matches: false,
            ..matching_play.clone()
        };
        assert_eq!(
            command_sync_plan(&[outdated_play]),
            vec![
                CommandSyncAction::Edit(KnownCommand::Play, 16),
                CommandSyncAction::Create(KnownCommand::MessagePlay)
            ]
        );
        let wrong_type = ExistingCommandShape {
            id: 14,
            name: MESSAGE_PLAY_COMMAND_NAME.into(),
            kind: CommandType::ChatInput,
            definition_matches: false,
        };
        assert_eq!(
            command_sync_plan(&[matching_play, wrong_type]),
            vec![CommandSyncAction::Create(KnownCommand::MessagePlay)]
        );
        assert_eq!(
            command_sync_plan(&[]),
            vec![
                CommandSyncAction::Create(KnownCommand::Play),
                CommandSyncAction::Create(KnownCommand::MessagePlay)
            ]
        );
    }
}
