use async_trait::async_trait;
use reqwest::{Client, Url};
use wotoha_core::TrackRequest;

use crate::{ResolveError, provider::MediaProvider};

use super::yt_dlp::{self, YtDlpSite};

macro_rules! yt_dlp_provider {
    ($provider:ident, $site:expr) => {
        #[derive(Clone, Debug, Default)]
        pub struct $provider;

        #[async_trait]
        impl MediaProvider for $provider {
            fn id(&self) -> &'static str {
                $site.provider_id()
            }

            fn supports(&self, raw_url: &str) -> bool {
                yt_dlp::supports_url($site, raw_url)
            }

            async fn probe(
                &self,
                raw_url: &str,
                _probe_client: &Client,
            ) -> Result<TrackRequest, ResolveError> {
                yt_dlp::probe(raw_url, $site)
                    .await
                    .map_err(|error| yt_dlp::resolve_error($site, error))
            }

            async fn refresh_playback(
                &self,
                request: &TrackRequest,
                _probe_client: &Client,
            ) -> Result<Option<TrackRequest>, ResolveError> {
                yt_dlp::refresh(request)
                    .await
                    .map(Some)
                    .map_err(|error| yt_dlp::resolve_error($site, error))
            }
        }
    };
}

yt_dlp_provider!(NiconicoProvider, YtDlpSite::Niconico);
yt_dlp_provider!(BandcampProvider, YtDlpSite::Bandcamp);
yt_dlp_provider!(TwitchProvider, YtDlpSite::Twitch);

#[derive(Clone, Debug, Default)]
pub struct SoundCloudProvider;

#[async_trait]
impl MediaProvider for SoundCloudProvider {
    fn id(&self) -> &'static str {
        "soundcloud"
    }

    fn supports(&self, raw_url: &str) -> bool {
        let Ok(url) = Url::parse(raw_url) else {
            return false;
        };
        matches!(
            url.host_str().map(|host| host.to_ascii_lowercase()),
            Some(host)
                if matches!(
                    host.as_str(),
                    "soundcloud.com" | "www.soundcloud.com" | "m.soundcloud.com" | "on.soundcloud.com"
                )
        )
    }

    async fn probe(
        &self,
        raw_url: &str,
        _probe_client: &Client,
    ) -> Result<TrackRequest, ResolveError> {
        yt_dlp::probe(raw_url, YtDlpSite::SoundCloud)
            .await
            .map_err(|error| yt_dlp::resolve_error(YtDlpSite::SoundCloud, error))
    }

    async fn refresh_playback(
        &self,
        request: &TrackRequest,
        _probe_client: &Client,
    ) -> Result<Option<TrackRequest>, ResolveError> {
        yt_dlp::refresh(request)
            .await
            .map(Some)
            .map_err(|error| yt_dlp::resolve_error(YtDlpSite::SoundCloud, error))
    }
}

#[derive(Clone, Debug, Default)]
pub struct XProvider;

#[async_trait]
impl MediaProvider for XProvider {
    fn id(&self) -> &'static str {
        "x"
    }

    fn supports(&self, raw_url: &str) -> bool {
        let Ok(url) = Url::parse(raw_url) else {
            return false;
        };
        let Some(host) = url.host_str().map(str::to_ascii_lowercase) else {
            return false;
        };
        if !matches!(
            host.as_str(),
            "twitter.com"
                | "www.twitter.com"
                | "mobile.twitter.com"
                | "x.com"
                | "www.x.com"
                | "mobile.x.com"
        ) {
            return false;
        }
        url.path_segments().is_some_and(|segments| {
            let segments = segments.collect::<Vec<_>>();
            segments.len() >= 3 && segments[1] == "status" && !segments[2].is_empty()
        })
    }

    async fn probe(
        &self,
        raw_url: &str,
        _probe_client: &Client,
    ) -> Result<TrackRequest, ResolveError> {
        yt_dlp::probe(raw_url, YtDlpSite::X)
            .await
            .map_err(|error| yt_dlp::resolve_error(YtDlpSite::X, error))
    }

    async fn refresh_playback(
        &self,
        request: &TrackRequest,
        _probe_client: &Client,
    ) -> Result<Option<TrackRequest>, ResolveError> {
        yt_dlp::refresh(request)
            .await
            .map(Some)
            .map_err(|error| yt_dlp::resolve_error(YtDlpSite::X, error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supports_soundcloud_short_links_and_x_aliases() {
        let soundcloud = SoundCloudProvider;
        assert!(soundcloud.supports("https://on.soundcloud.com/abc123"));
        assert!(soundcloud.supports("https://soundcloud.com/artist/track"));
        assert!(!soundcloud.supports("https://example.com/artist/track"));

        let x = XProvider;
        assert!(x.supports("https://x.com/artist/status/123"));
        assert!(x.supports("https://twitter.com/artist/status/123"));
        assert!(!x.supports("https://x.com/artist"));
    }

    #[test]
    fn preserves_niconico_bandcamp_and_twitch_url_forms() {
        let niconico = NiconicoProvider;
        assert!(niconico.supports("https://nicovideo.jp/watch/sm9"));
        assert!(niconico.supports("https://www.nicovideo.jp/watch/sm9"));
        assert!(niconico.supports("https://nico.ms/sm9"));
        assert!(!niconico.supports("https://www.nicovideo.jp.evil.example/watch/sm9"));

        let bandcamp = BandcampProvider;
        assert!(bandcamp.supports("https://cloudkicker.bandcamp.com/track/94-days"));
        assert!(bandcamp.supports("https://sub.label.bandcamp.com/track/94-days"));
        assert!(!bandcamp.supports("https://cloudkicker.bandcamp.com/album/hello"));
        assert!(!bandcamp.supports("https://bandcamp.com/track/94-days"));

        let twitch = TwitchProvider;
        assert!(twitch.supports("https://twitch.tv/riotgames"));
        assert!(twitch.supports("https://www.twitch.tv/RiotGames"));
        assert!(twitch.supports("https://m.twitch.tv/videos/106400740"));
        assert!(!twitch.supports("https://www.twitch.tv/clip/some-clip"));
        assert!(!twitch.supports("https://www.twitch.tv/directory"));
    }
}
