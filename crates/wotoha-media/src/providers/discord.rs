use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use reqwest::{
    Client, StatusCode,
    header::{CONTENT_RANGE, CONTENT_TYPE, RANGE},
};
use tracing::debug;
use wotoha_core::{
    PreparedRangeMode, PreparedSource, TrackMetadata, TrackRequest,
    attachment::{
        DISCORD_ATTACHMENT_PROVIDER_ID, DiscordAttachment, is_discord_attachment_url,
        is_playable_attachment,
    },
};

use super::attachment_duration::lookup_attachment_duration;
use crate::{ResolveError, provider::MediaProvider};

const RANGE_CHUNK_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Clone, Debug, Default)]
pub struct DiscordAttachmentProvider;

#[async_trait]
impl MediaProvider for DiscordAttachmentProvider {
    fn id(&self) -> &'static str {
        DISCORD_ATTACHMENT_PROVIDER_ID
    }

    fn supports(&self, raw_url: &str) -> bool {
        is_discord_attachment_url(raw_url)
    }

    async fn probe(
        &self,
        raw_url: &str,
        probe_client: &Client,
    ) -> Result<TrackRequest, ResolveError> {
        let attachment = DiscordAttachment::parse(raw_url)
            .ok_or_else(|| ResolveError::Parse("invalid Discord attachment URL".to_owned()))?;
        if attachment.is_expired_at(unix_now_seconds()) {
            return Err(ResolveError::AttachmentUnavailable);
        }

        // One byte is enough to learn the type and the total length.
        let response = probe_client
            .get(raw_url)
            .header(RANGE, "bytes=0-0")
            .send()
            .await
            .map_err(request_error)?;
        let header = |name| {
            response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
        };
        let content_length = check_response(
            response.status(),
            &attachment.file_name,
            header(CONTENT_TYPE),
            header(CONTENT_RANGE),
        )?;
        drop(response);
        let duration = lookup_attachment_duration(
            raw_url.to_owned(),
            attachment.file_name.clone(),
            content_length,
        )
        .await;
        if duration.is_none() {
            debug!("Discord attachment duration is unavailable");
        }
        Ok(attachment_request(
            raw_url,
            &attachment,
            content_length,
            duration,
        ))
    }
}

fn check_response(
    status: StatusCode,
    file_name: &str,
    content_type: Option<&str>,
    content_range: Option<&str>,
) -> Result<u64, ResolveError> {
    if matches!(
        status,
        StatusCode::FORBIDDEN | StatusCode::NOT_FOUND | StatusCode::GONE
    ) {
        return Err(ResolveError::AttachmentUnavailable);
    }
    if status == StatusCode::RANGE_NOT_SATISFIABLE {
        return Err(ResolveError::UnsupportedAttachment);
    }
    if status != StatusCode::PARTIAL_CONTENT {
        return Err(ResolveError::Parse(format!(
            "Discord attachment range request returned status {}",
            status.as_u16()
        )));
    }
    if !is_playable_attachment(file_name, content_type) {
        return Err(ResolveError::UnsupportedAttachment);
    }
    content_range
        .and_then(|value| value.rsplit_once('/'))
        .and_then(|(_, total)| total.parse::<u64>().ok())
        .filter(|total| *total > 0)
        .ok_or_else(|| ResolveError::Parse("missing Discord attachment length".to_owned()))
}

fn attachment_request(
    raw_url: &str,
    attachment: &DiscordAttachment,
    content_length: u64,
    duration: Option<std::time::Duration>,
) -> TrackRequest {
    TrackRequest::new(
        DISCORD_ATTACHMENT_PROVIDER_ID,
        format!("discord:attachment:{}", attachment.attachment_id),
        raw_url.to_owned(),
        attachment.unsigned_url.clone(),
        // Restart recovery resolves this URL again, so it keeps the signature.
        raw_url.to_owned(),
        PreparedSource::http_with_range_mode(
            raw_url.to_owned(),
            Vec::new(),
            Some(content_length),
            Some(RANGE_CHUNK_BYTES),
            PreparedRangeMode::SeekableHeader,
            attachment.expires_at_unix,
        ),
        // The page URL stays empty: a link would expose the signature or be dead.
        TrackMetadata::new(attachment.title(), "", "", None, duration),
    )
}

/// `reqwest::Error` includes the request URL, which contains the signature.
fn request_error(error: reqwest::Error) -> ResolveError {
    ResolveError::Request(error.without_url())
}

fn unix_now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIGNED: &str =
        "https://cdn.discordapp.com/attachments/123/456/My_Song.mp3?ex=ffffffff&is=1&hm=secret";

    #[test]
    fn builds_a_seekable_request_without_exposing_the_signature() {
        let attachment = DiscordAttachment::parse(SIGNED).unwrap();
        let request = attachment_request(
            SIGNED,
            &attachment,
            1_000,
            Some(std::time::Duration::from_secs(180)),
        );

        assert_eq!(request.provider_id.as_ref(), "discord");
        assert_eq!(request.canonical_key.as_ref(), "discord:attachment:456");
        assert_eq!(request.source_url.as_ref(), SIGNED);
        assert_eq!(request.metadata.title.as_ref(), "My Song");
        assert_eq!(
            request.metadata.duration,
            Some(std::time::Duration::from_secs(180))
        );
        assert!(request.metadata.uri.is_empty());
        assert!(!request.canonical_url.contains("secret"));
        let PreparedSource::Http {
            content_length,
            range_mode,
            expires_at_unix,
            ..
        } = request.prepared
        else {
            panic!("attachments use direct HTTP");
        };
        assert_eq!(content_length, Some(1_000));
        assert_eq!(range_mode, PreparedRangeMode::SeekableHeader);
        assert_eq!(expires_at_unix, Some(0xffff_ffff));
    }

    #[test]
    fn response_checks_separate_missing_unsupported_and_playable_files() {
        let check = |status, content_type, content_range| {
            check_response(status, "a.mp3", content_type, content_range)
        };
        assert_eq!(
            check(
                StatusCode::PARTIAL_CONTENT,
                Some("audio/mpeg"),
                Some("bytes 0-0/42")
            )
            .unwrap(),
            42
        );
        assert!(matches!(
            check(StatusCode::NOT_FOUND, None, None),
            Err(ResolveError::AttachmentUnavailable)
        ));
        assert!(matches!(
            check(
                StatusCode::PARTIAL_CONTENT,
                Some("image/png"),
                Some("bytes 0-0/42")
            ),
            Err(ResolveError::UnsupportedAttachment)
        ));
        assert!(matches!(
            check(StatusCode::RANGE_NOT_SATISFIABLE, None, None),
            Err(ResolveError::UnsupportedAttachment)
        ));
        assert!(check(StatusCode::OK, Some("audio/mpeg"), None).is_err());
        assert!(
            check(
                StatusCode::PARTIAL_CONTENT,
                Some("audio/mpeg"),
                Some("bytes 0-0/*")
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn expired_attachments_fail_before_any_request() {
        let error = DiscordAttachmentProvider
            .probe(
                "https://cdn.discordapp.com/attachments/1/2/a.mp3?ex=1&hm=secret",
                &Client::new(),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, ResolveError::AttachmentUnavailable));
    }
}
