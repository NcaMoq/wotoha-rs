use async_trait::async_trait;
use reqwest::{Client, Url};
use wotoha_core::TrackRequest;

use crate::{ResolveError, provider::MediaProvider};

use super::yt_dlp::{self, YtDlpSite};

/// YouTube extraction is deliberately delegated to yt-dlp. The resolver owns
/// caching and stream-target validation; this provider owns URL routing and
/// refreshes short-lived playback URLs.
#[derive(Clone, Debug, Default)]
pub struct YouTubeProvider;

#[async_trait]
impl MediaProvider for YouTubeProvider {
    fn id(&self) -> &'static str {
        "youtube"
    }

    fn supports(&self, raw_url: &str) -> bool {
        let Ok(url) = Url::parse(raw_url) else {
            return false;
        };
        matches!(url.host_str().map(|host| host.to_ascii_lowercase()), Some(host) if matches!(host.as_str(), "youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com" | "youtu.be"))
    }

    async fn probe(
        &self,
        raw_url: &str,
        _probe_client: &Client,
    ) -> Result<TrackRequest, ResolveError> {
        yt_dlp::probe(raw_url, YtDlpSite::YouTube)
            .await
            .map_err(|error| yt_dlp::resolve_error(YtDlpSite::YouTube, error))
    }

    async fn refresh_playback(
        &self,
        request: &TrackRequest,
        _probe_client: &Client,
    ) -> Result<Option<TrackRequest>, ResolveError> {
        yt_dlp::refresh(request)
            .await
            .map(Some)
            .map_err(|error| yt_dlp::resolve_error(YtDlpSite::YouTube, error))
    }

    async fn refresh_playback_after_rejection(
        &self,
        request: &TrackRequest,
        _probe_client: &Client,
    ) -> Result<Option<TrackRequest>, ResolveError> {
        tracing::info!(
            provider_id = self.id(),
            canonical_key = request.canonical_key.as_ref(),
            "YouTube media source was rejected; refreshing with default clients and a new session"
        );
        yt_dlp::refresh_after_rejection(request)
            .await
            .map(Some)
            .map_err(|error| yt_dlp::resolve_error(YtDlpSite::YouTube, error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn supports_common_youtube_hosts() {
        let provider = YouTubeProvider;
        assert!(provider.supports("https://www.youtube.com/watch?v=dQw4w9WgXcQ"));
        assert!(provider.supports("https://youtu.be/dQw4w9WgXcQ"));
        assert!(!provider.supports("https://example.com/watch?v=dQw4w9WgXcQ"));
    }
}
