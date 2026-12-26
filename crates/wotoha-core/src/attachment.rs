//! Discord message attachments as a playable source.
//!
//! Attachment URLs are signed and expire. The signature must stay out of logs,
//! telemetry, and user interfaces; only the playback request itself needs it.

use url::{Url, form_urlencoded};

use crate::url::is_safe_https_url;

pub const DISCORD_ATTACHMENT_PROVIDER_ID: &str = "discord";

const ATTACHMENT_HOST: &str = "cdn.discordapp.com";
const TITLE_FRAGMENT_KEY: &str = "title";
const MAX_TITLE_CHARS: usize = 200;
const PLAYABLE_EXTENSIONS: &[&str] = &[
    "aac", "flac", "m4a", "m4b", "m4v", "mka", "mkv", "mov", "mp3", "mp4", "oga", "ogg", "opus",
    "wav", "webm",
];

/// The parts of an attachment URL that are safe to keep apart from playback.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiscordAttachment {
    pub attachment_id: String,
    pub file_name: String,
    /// URL without the signature or the title hint.
    pub unsigned_url: String,
    pub expires_at_unix: Option<u64>,
    title_hint: Option<String>,
}

impl DiscordAttachment {
    /// Accepts only `https://cdn.discordapp.com/attachments/<id>/<id>/<name>`
    /// and the `ephemeral-attachments` form. Other files on that host, such as
    /// avatars and emoji, are not attachments.
    pub fn parse(raw_url: &str) -> Option<Self> {
        if !is_safe_https_url(raw_url) {
            return None;
        }
        let mut url = Url::parse(raw_url).ok()?;
        if !url.host_str()?.eq_ignore_ascii_case(ATTACHMENT_HOST) {
            return None;
        }
        let segments = url.path_segments()?.collect::<Vec<_>>();
        let [kind, channel_id, attachment_id, file_name] = segments.as_slice() else {
            return None;
        };
        if !matches!(*kind, "attachments" | "ephemeral-attachments")
            || !is_snowflake(channel_id)
            || !is_snowflake(attachment_id)
            || file_name.is_empty()
        {
            return None;
        }
        let attachment_id = (*attachment_id).to_owned();
        let file_name = percent_decode(file_name);
        let expires_at_unix = url
            .query_pairs()
            .find(|(key, _)| key == "ex")
            .and_then(|(_, value)| u64::from_str_radix(&value, 16).ok());
        let title_hint = url.fragment().and_then(|fragment| {
            form_urlencoded::parse(fragment.as_bytes())
                .find(|(key, _)| key == TITLE_FRAGMENT_KEY)
                .map(|(_, value)| clean_title(&value))
                .filter(|title| !title.is_empty())
        });
        url.set_query(None);
        url.set_fragment(None);
        Some(Self {
            attachment_id,
            file_name,
            unsigned_url: url.to_string(),
            expires_at_unix,
            title_hint,
        })
    }

    /// The title supplied with the message, or the file name without its extension.
    pub fn title(&self) -> String {
        if let Some(title) = &self.title_hint {
            return title.clone();
        }
        let stem =
            split_extension(&self.file_name).map_or(self.file_name.as_str(), |(stem, _)| stem);
        let title = clean_title(&stem.replace('_', " "));
        if title.is_empty() {
            self.file_name.clone()
        } else {
            title
        }
    }

    pub fn is_expired_at(&self, unix_seconds: u64) -> bool {
        self.expires_at_unix
            .is_some_and(|expires_at| expires_at <= unix_seconds)
    }
}

pub fn is_discord_attachment_url(raw_url: &str) -> bool {
    DiscordAttachment::parse(raw_url).is_some()
}

/// Attaches the original title to an attachment URL.
///
/// Discord removes characters such as Japanese text from the name in the URL.
/// The fragment keeps the title with the source across queueing and restarts,
/// and HTTP clients never send a fragment to the server.
pub fn with_attachment_title(raw_url: &str, title: &str) -> Option<String> {
    DiscordAttachment::parse(raw_url)?;
    let mut url = Url::parse(raw_url).ok()?;
    let title = clean_title(split_extension(title).map_or(title, |(stem, _)| stem));
    if title.is_empty() {
        url.set_fragment(None);
    } else {
        let fragment = form_urlencoded::Serializer::new(String::new())
            .append_pair(TITLE_FRAGMENT_KEY, &title)
            .finish();
        url.set_fragment(Some(&fragment));
    }
    Some(url.to_string())
}

/// Whether the decoder can be expected to play a file with this name and type.
///
/// Discord derives the type from the upload, so a known type that is neither
/// audio nor video wins over a misleading extension.
pub fn is_playable_attachment(file_name: &str, content_type: Option<&str>) -> bool {
    let known_extension = split_extension(file_name).is_some();
    let content_type = content_type
        .and_then(|value| value.split(';').next())
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty());
    match content_type.as_deref() {
        None | Some("application/octet-stream" | "binary/octet-stream" | "application/ogg") => {
            known_extension
        }
        Some(value) if value.starts_with("audio/") || value.starts_with("video/") => {
            known_extension || !file_name.contains('.')
        }
        Some(_) => false,
    }
}

/// Splits a playable extension from a file name. Other dots belong to the name.
fn split_extension(file_name: &str) -> Option<(&str, &str)> {
    file_name.rsplit_once('.').filter(|(_, extension)| {
        PLAYABLE_EXTENSIONS
            .iter()
            .any(|known| extension.eq_ignore_ascii_case(known))
    })
}

fn is_snowflake(value: &str) -> bool {
    !value.is_empty() && value.len() <= 20 && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn clean_title(title: &str) -> String {
    title
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(MAX_TITLE_CHARS)
        .collect()
}

fn percent_decode(segment: &str) -> String {
    let bytes = segment.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let escaped = (bytes[index] == b'%')
            .then(|| bytes.get(index + 1..index + 3))
            .flatten()
            .and_then(|digits| {
                let high = char::from(digits[0]).to_digit(16)?;
                let low = char::from(digits[1]).to_digit(16)?;
                u8::try_from(high * 16 + low).ok()
            });
        if let Some(byte) = escaped {
            decoded.push(byte);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

#[cfg(test)]
mod tests {
    use super::{
        DiscordAttachment, is_discord_attachment_url, is_playable_attachment, with_attachment_title,
    };

    const SIGNED: &str = "https://cdn.discordapp.com/attachments/123/456/My_Song.mp3?ex=65d903de&is=65c68ede&hm=2481f30d&";

    #[test]
    fn accepts_only_attachment_paths_on_the_discord_cdn() {
        assert!(is_discord_attachment_url(SIGNED));
        assert!(is_discord_attachment_url(
            "https://cdn.discordapp.com/ephemeral-attachments/1/2/a.ogg?ex=1"
        ));
        for rejected in [
            "http://cdn.discordapp.com/attachments/123/456/a.mp3",
            "https://cdn.discordapp.com/avatars/123/456.png",
            "https://cdn.discordapp.com/attachments/123/a.mp3",
            "https://cdn.discordapp.com/attachments/abc/456/a.mp3",
            "https://cdn.discordapp.com/attachments/123/456/",
            "https://cdn.discordapp.com/attachments/123/456/a.mp3/extra",
            "https://cdn.discordapp.com/attachments/../emojis/1/2/a.mp3",
            "https://cdn.discordapp.com.example.com/attachments/123/456/a.mp3",
            "https://user@cdn.discordapp.com/attachments/123/456/a.mp3",
            "https://cdn.discordapp.com:8443/attachments/123/456/a.mp3",
            "https://media.discordapp.net/attachments/123/456/a.mp3",
        ] {
            assert!(!is_discord_attachment_url(rejected), "{rejected}");
        }
    }

    #[test]
    fn separates_the_signature_and_reads_the_expiry() {
        let attachment = DiscordAttachment::parse(SIGNED).unwrap();
        assert_eq!(attachment.attachment_id, "456");
        assert_eq!(attachment.expires_at_unix, Some(0x65d9_03de));
        assert_eq!(
            attachment.unsigned_url,
            "https://cdn.discordapp.com/attachments/123/456/My_Song.mp3"
        );
        assert!(attachment.is_expired_at(0x65d9_03de));
        assert!(!attachment.is_expired_at(0x65d9_03dd));
        let unsigned = DiscordAttachment::parse(&attachment.unsigned_url).unwrap();
        assert!(!unsigned.is_expired_at(u64::MAX));
    }

    #[test]
    fn titles_come_from_the_hint_or_the_decoded_file_name() {
        assert_eq!(DiscordAttachment::parse(SIGNED).unwrap().title(), "My Song");
        let encoded = "https://cdn.discordapp.com/attachments/1/2/%E9%9F%B3%E8%91%89%0Av1.2.flac";
        assert_eq!(
            DiscordAttachment::parse(encoded).unwrap().title(),
            "音葉 v1.2"
        );
        let malformed = "https://cdn.discordapp.com/attachments/1/2/50%25_%zz.wav";
        assert_eq!(
            DiscordAttachment::parse(malformed).unwrap().title(),
            "50% %zz"
        );

        let titled = with_attachment_title(SIGNED, "夜 & 海 #1.mp3").unwrap();
        let attachment = DiscordAttachment::parse(&titled).unwrap();
        assert_eq!(attachment.title(), "夜 & 海 #1");
        assert_eq!(attachment.expires_at_unix, Some(0x65d9_03de));
        assert!(!attachment.unsigned_url.contains('#'));
        assert_eq!(with_attachment_title(SIGNED, " ").unwrap(), SIGNED);
        assert_eq!(
            with_attachment_title("https://example.com/a.mp3", "a"),
            None
        );
    }

    #[test]
    fn playable_files_need_a_media_type_or_a_known_extension() {
        assert!(is_playable_attachment("a.mp3", Some("audio/mpeg")));
        assert!(is_playable_attachment("a.MP4", Some("video/mp4")));
        assert!(is_playable_attachment("a.opus", None));
        assert!(is_playable_attachment(
            "a.flac",
            Some("application/octet-stream")
        ));
        assert!(is_playable_attachment(
            "voice",
            Some("audio/ogg; codecs=opus")
        ));
        assert!(!is_playable_attachment("a.png", Some("image/png")));
        assert!(!is_playable_attachment("a.mp3", Some("text/html")));
        assert!(!is_playable_attachment("a.wma", Some("audio/x-ms-wma")));
        assert!(!is_playable_attachment("a.zip", None));
    }
}
