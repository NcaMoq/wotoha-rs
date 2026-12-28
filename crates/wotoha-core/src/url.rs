use std::net::IpAddr;

use url::Url;

use crate::attachment::{DISCORD_ATTACHMENT_PROVIDER_ID, is_discord_attachment_url};

#[derive(Clone, Copy)]
struct HostPolicy {
    exact: &'static [&'static str],
    suffixes: &'static [&'static str],
}

#[derive(Clone, Copy)]
struct ProviderUrlPolicy {
    provider_id: &'static str,
    track: HostPolicy,
    playback: HostPolicy,
}

const YOUTUBE_TRACK_POLICY: HostPolicy = HostPolicy {
    exact: &[
        "youtube.com",
        "www.youtube.com",
        "m.youtube.com",
        "music.youtube.com",
        "youtu.be",
    ],
    suffixes: &[],
};

const YOUTUBE_PLAYBACK_POLICY: HostPolicy = HostPolicy {
    exact: &[
        "googlevideo.com",
        "manifest.googlevideo.com",
        "youtube.com",
        "www.youtube.com",
        "music.youtube.com",
    ],
    suffixes: &[".googlevideo.com", ".youtube.com"],
};

const SOUNDCLOUD_TRACK_POLICY: HostPolicy = HostPolicy {
    exact: &[
        "soundcloud.com",
        "www.soundcloud.com",
        "m.soundcloud.com",
        "on.soundcloud.com",
    ],
    suffixes: &[],
};

const SOUNDCLOUD_PLAYBACK_POLICY: HostPolicy = HostPolicy {
    exact: &["sndcdn.com"],
    suffixes: &[".sndcdn.com", ".media-streaming.soundcloud.cloud"],
};

const X_TRACK_POLICY: HostPolicy = HostPolicy {
    exact: &[
        "twitter.com",
        "www.twitter.com",
        "mobile.twitter.com",
        "x.com",
        "www.x.com",
        "mobile.x.com",
    ],
    suffixes: &[],
};

const X_PLAYBACK_POLICY: HostPolicy = HostPolicy {
    exact: &["video.twimg.com"],
    suffixes: &[".video.twimg.com"],
};

const NICONICO_TRACK_POLICY: HostPolicy = HostPolicy {
    exact: &["nicovideo.jp", "www.nicovideo.jp", "nico.ms"],
    suffixes: &[],
};

const NICONICO_PLAYBACK_POLICY: HostPolicy = HostPolicy {
    exact: &[
        "nicovideo.jp",
        "www.nicovideo.jp",
        "delivery.domand.nicovideo.jp",
        "asset.domand.nicovideo.jp",
        "domand.nicovideo.jp",
        "dmc.nico",
        "api.dmc.nico",
    ],
    suffixes: &[
        ".nicovideo.jp",
        ".domand.nicovideo.jp",
        ".dmc.nico",
        ".nimg.jp",
    ],
};

const BANDCAMP_TRACK_POLICY: HostPolicy = HostPolicy {
    exact: &["bandcamp.com"],
    suffixes: &[".bandcamp.com"],
};

const BANDCAMP_PLAYBACK_POLICY: HostPolicy = HostPolicy {
    exact: &["bcbits.com"],
    suffixes: &[".bcbits.com"],
};

const VIMEO_TRACK_POLICY: HostPolicy = HostPolicy {
    exact: &["vimeo.com", "www.vimeo.com", "player.vimeo.com"],
    suffixes: &[],
};

const VIMEO_PLAYBACK_POLICY: HostPolicy = HostPolicy {
    exact: &[
        "player.vimeo.com",
        "vod-progressive.akamaized.net",
        "vod-adaptive.akamaized.net",
    ],
    suffixes: &[".vimeocdn.com"],
};

const TWITCH_TRACK_POLICY: HostPolicy = HostPolicy {
    exact: &["twitch.tv", "www.twitch.tv", "m.twitch.tv"],
    suffixes: &[],
};

const TWITCH_PLAYBACK_POLICY: HostPolicy = HostPolicy {
    exact: &["usher.ttvnw.net"],
    suffixes: &[".ttvnw.net"],
};

const PROVIDER_URL_POLICIES: &[ProviderUrlPolicy] = &[
    ProviderUrlPolicy {
        provider_id: "youtube",
        track: YOUTUBE_TRACK_POLICY,
        playback: YOUTUBE_PLAYBACK_POLICY,
    },
    ProviderUrlPolicy {
        provider_id: "soundcloud",
        track: SOUNDCLOUD_TRACK_POLICY,
        playback: SOUNDCLOUD_PLAYBACK_POLICY,
    },
    ProviderUrlPolicy {
        provider_id: "x",
        track: X_TRACK_POLICY,
        playback: X_PLAYBACK_POLICY,
    },
    ProviderUrlPolicy {
        provider_id: "niconico",
        track: NICONICO_TRACK_POLICY,
        playback: NICONICO_PLAYBACK_POLICY,
    },
    ProviderUrlPolicy {
        provider_id: "bandcamp",
        track: BANDCAMP_TRACK_POLICY,
        playback: BANDCAMP_PLAYBACK_POLICY,
    },
    ProviderUrlPolicy {
        provider_id: "vimeo",
        track: VIMEO_TRACK_POLICY,
        playback: VIMEO_PLAYBACK_POLICY,
    },
    ProviderUrlPolicy {
        provider_id: "twitch",
        track: TWITCH_TRACK_POLICY,
        playback: TWITCH_PLAYBACK_POLICY,
    },
];

const MAX_SAFE_URL_BYTES: usize = 16 * 1024;

pub fn is_allowed_track_url(raw_url: &str) -> bool {
    is_allowed_by_any(raw_url, |policy| policy.track)
}

/// Track pages of the supported services plus Discord message attachments.
///
/// Entry points that must not accept attachments keep using
/// [`is_allowed_track_url`].
pub fn is_allowed_source_url(raw_url: &str) -> bool {
    is_allowed_track_url(raw_url) || is_discord_attachment_url(raw_url)
}

pub fn is_allowed_prepared_url(provider_id: &str, raw_url: &str) -> bool {
    // The CDN host also serves unrelated files, so a host check is not enough.
    if provider_id == DISCORD_ATTACHMENT_PROVIDER_ID {
        return is_discord_attachment_url(raw_url);
    }
    let Some(policy) = provider_policy(provider_id) else {
        return false;
    };

    is_allowed_url(raw_url, policy.playback)
        || (provider_id == "twitch" && is_twitch_cloudfront_playback_url(raw_url))
}

fn is_twitch_cloudfront_playback_url(raw_url: &str) -> bool {
    let Ok(url) = Url::parse(raw_url) else {
        return false;
    };
    if !is_safe_url_shape(&url) {
        return false;
    }
    let Some(host) = normalize_host(&url) else {
        return false;
    };
    let Some(label) = host.strip_suffix(".cloudfront.net") else {
        return false;
    };
    let Some(suffix) = label.strip_prefix('d') else {
        return false;
    };
    (11..=14).contains(&suffix.len())
        && suffix
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        && !suffix.contains('.')
}

pub fn is_allowed_runtime_redirect_url(raw_url: &str) -> bool {
    is_allowed_by_any(raw_url, |policy| policy.playback)
}

/// Returns whether a URL has the safe shape accepted at an external boundary.
/// Host allowlisting is deliberately a separate decision made by the caller.
pub fn is_safe_https_url(raw_url: &str) -> bool {
    let Ok(url) = Url::parse(raw_url) else {
        return false;
    };
    is_safe_url_shape(&url)
}

/// Compares scheme, normalized host, and effective port.
pub fn same_url_origin(left: &str, right: &str) -> bool {
    let Ok(left) = Url::parse(left) else {
        return false;
    };
    let Ok(right) = Url::parse(right) else {
        return false;
    };

    if !is_safe_url_shape(&left) || !is_safe_url_shape(&right) {
        return false;
    }

    match (normalize_host(&left), normalize_host(&right)) {
        (Some(left_host), Some(right_host)) => {
            left.scheme() == right.scheme()
                && left_host == right_host
                && left.port_or_known_default() == right.port_or_known_default()
        }
        _ => false,
    }
}

pub fn summarize_url_for_logs(raw_url: &str) -> String {
    let Ok(url) = Url::parse(raw_url) else {
        return "<invalid-url>".to_owned();
    };

    let Some(host) = url.host_str() else {
        return "<invalid-url>".to_owned();
    };

    let redacted_path = if url.path().is_empty() || url.path() == "/" {
        "/"
    } else {
        "/[redacted]"
    };

    format!(
        "{}://{}{}",
        url.scheme(),
        host.to_ascii_lowercase(),
        redacted_path
    )
}

fn provider_policy(provider_id: &str) -> Option<ProviderUrlPolicy> {
    PROVIDER_URL_POLICIES
        .iter()
        .copied()
        .find(|policy| policy.provider_id == provider_id)
}

fn is_allowed_by_any<F>(raw_url: &str, policy_of: F) -> bool
where
    F: Fn(ProviderUrlPolicy) -> HostPolicy,
{
    let Ok(url) = Url::parse(raw_url) else {
        return false;
    };
    if !is_safe_url_shape(&url) {
        return false;
    }
    let Some(host) = normalize_host(&url) else {
        return false;
    };

    PROVIDER_URL_POLICIES
        .iter()
        .copied()
        .any(|policy| policy_matches_host(policy_of(policy), &host))
}

fn is_allowed_url(raw_url: &str, policy: HostPolicy) -> bool {
    let Ok(url) = Url::parse(raw_url) else {
        return false;
    };
    if !is_safe_url_shape(&url) {
        return false;
    }

    let Some(host) = normalize_host(&url) else {
        return false;
    };

    policy_matches_host(policy, &host)
}

fn policy_matches_host(policy: HostPolicy, host: &str) -> bool {
    policy.exact.contains(&host) || policy.suffixes.iter().any(|suffix| host.ends_with(suffix))
}

fn is_safe_url_shape(url: &Url) -> bool {
    url.as_str().len() <= MAX_SAFE_URL_BYTES
        && url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port_or_known_default() == Some(443)
        && normalize_host(url).is_some()
}

fn normalize_host(url: &Url) -> Option<String> {
    let host = url.host_str()?.to_ascii_lowercase();
    if host == "localhost" {
        return None;
    }
    if host.parse::<IpAddr>().is_ok() {
        return None;
    }
    Some(host)
}

#[cfg(test)]
mod tests {
    use super::{
        is_allowed_prepared_url, is_allowed_runtime_redirect_url, is_allowed_source_url,
        is_allowed_track_url, is_safe_https_url, same_url_origin, summarize_url_for_logs,
    };

    #[test]
    fn allows_expected_track_inputs() {
        assert!(is_allowed_track_url(
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ"
        ));
        assert!(is_allowed_track_url(
            "https://cloudkicker.bandcamp.com/track/94-days"
        ));
        assert!(is_allowed_track_url("https://www.nicovideo.jp/watch/sm9"));
        assert!(is_allowed_track_url("https://nico.ms/sm9"));
        assert!(is_allowed_track_url("https://www.twitch.tv/RiotGames"));
        assert!(is_allowed_track_url("https://m.twitch.tv/videos/106400740"));
        assert!(!is_allowed_track_url(
            "http://www.youtube.com/watch?v=dQw4w9WgXcQ"
        ));
        assert!(!is_allowed_track_url("https://127.0.0.1/track"));
    }

    #[test]
    fn attachments_are_a_source_but_not_a_track_page() {
        let attachment = "https://cdn.discordapp.com/attachments/1/2/a.mp3?ex=65d903de";
        assert!(is_allowed_source_url(attachment));
        assert!(!is_allowed_track_url(attachment));
        assert!(!is_allowed_runtime_redirect_url(attachment));
        assert!(is_allowed_prepared_url("discord", attachment));
        assert!(!is_allowed_prepared_url("youtube", attachment));
        assert!(!is_allowed_prepared_url(
            "discord",
            "https://cdn.discordapp.com/avatars/1/2.png"
        ));
        assert!(is_allowed_source_url("https://youtu.be/dQw4w9WgXcQ"));
    }

    #[test]
    fn allows_only_provider_specific_playback_hosts() {
        assert!(is_allowed_prepared_url(
            "youtube",
            "https://rr1---sn.example.googlevideo.com/videoplayback?id=123",
        ));
        assert!(is_allowed_prepared_url(
            "vimeo",
            "https://vod-progressive.akamaized.net/exp=1/video.mp4",
        ));
        assert!(is_allowed_prepared_url(
            "soundcloud",
            "https://playback.media-streaming.soundcloud.cloud/audio/playlist.m3u8",
        ));
        assert!(is_allowed_prepared_url(
            "soundcloud",
            "https://cf-media.sndcdn.com/audio/segment.m4s",
        ));
        assert!(is_allowed_prepared_url(
            "x",
            "https://video.twimg.com/ext_tw_video/123/pu/pl/audio.m3u8?tag=12",
        ));
        assert!(!is_allowed_prepared_url(
            "youtube",
            "https://example.com/videoplayback",
        ));
        assert!(!is_allowed_prepared_url(
            "soundcloud",
            "https://soundcloud.cloud/audio/segment.m4s",
        ));
        assert!(!is_allowed_prepared_url(
            "soundcloud",
            "https://unrelated.soundcloud.cloud/audio/segment.m4s",
        ));
        assert!(is_allowed_prepared_url(
            "niconico",
            "https://delivery.domand.nicovideo.jp/media/audio.m3u8",
        ));
        assert!(is_allowed_prepared_url(
            "niconico",
            "https://asset.domand.nicovideo.jp/media/key.bin",
        ));
        assert!(!is_allowed_prepared_url(
            "niconico",
            "https://delivery.domand.nicovideo.jp.evil.example/media/audio.m3u8",
        ));
        assert!(is_allowed_prepared_url(
            "bandcamp",
            "https://t4.bcbits.com/stream/audio.mp3",
        ));
        assert!(!is_allowed_prepared_url(
            "bandcamp",
            "https://bcbits.com.evil.example/stream/audio.mp3",
        ));
        assert!(is_allowed_prepared_url(
            "twitch",
            "https://usher.ttvnw.net/api/channel/hls/riotgames.m3u8",
        ));
        assert!(is_allowed_prepared_url(
            "twitch",
            "https://video-weaver.tyo01.hls.ttvnw.net/v1/playlist.m3u8",
        ));
        assert!(is_allowed_prepared_url(
            "twitch",
            "https://d2nvs31859zcd8.cloudfront.net/twitch/106400740/audio_only/index-dvr.m3u8",
        ));
        assert!(!is_allowed_prepared_url(
            "youtube",
            "https://d2nvs31859zcd8.cloudfront.net/twitch/segment.ts",
        ));
        assert!(!is_allowed_prepared_url(
            "niconico",
            "https://d2nvs31859zcd8.cloudfront.net/segment.ts",
        ));
        assert!(!is_allowed_prepared_url(
            "twitch",
            "https://xd2nvs31859zcd8.cloudfront.net/segment.ts",
        ));
        assert!(!is_allowed_prepared_url(
            "twitch",
            "https://d2nvs31859zcd8.extra.cloudfront.net/segment.ts",
        ));
        assert!(!is_allowed_prepared_url(
            "twitch",
            "https://d2nvs31859zcd8.cloudfront.net.evil.example/segment.ts",
        ));
        assert!(!is_allowed_prepared_url(
            "twitch",
            "https://evil.example/playlist.m3u8",
        ));
    }

    #[test]
    fn runtime_redirect_allowlist_covers_known_media_hosts() {
        assert!(is_allowed_runtime_redirect_url(
            "https://cf-hls-media.sndcdn.com/media/playlist.m3u8",
        ));
        assert!(is_allowed_runtime_redirect_url(
            "https://playback.media-streaming.soundcloud.cloud/audio/playlist.m3u8",
        ));
        assert!(is_allowed_runtime_redirect_url(
            "https://video-weaver.tyo01.hls.ttvnw.net/v1/playlist.m3u8",
        ));
        assert!(!is_allowed_runtime_redirect_url(
            "https://d2nvs31859zcd8.cloudfront.net/twitch/segment.ts",
        ));
        assert!(!is_allowed_runtime_redirect_url(
            "https://malicious.example/playlist.m3u8",
        ));
    }

    #[test]
    fn log_summary_redacts_path_query_and_fragment() {
        let summary = summarize_url_for_logs("https://vimeo.com/76979871/secretshare?h=abc#frag");
        assert_eq!(summary, "https://vimeo.com/[redacted]");
    }

    #[test]
    fn compares_hosts_after_normalization() {
        assert!(same_url_origin(
            "https://www.nicovideo.jp/watch/sm9",
            "https://www.nicovideo.jp/api/watch/v3/sm9",
        ));
        assert!(!same_url_origin(
            "https://www.nicovideo.jp/watch/sm9",
            "https://asset.domand.nicovideo.jp/media/segment.ts",
        ));
    }

    #[test]
    fn rejects_credentials_non_default_ports_and_oversized_urls() {
        assert!(!is_safe_https_url(
            "https://user:pass@www.youtube.com/watch?v=id"
        ));
        assert!(!is_safe_https_url(
            "https://www.youtube.com:8443/watch?v=id"
        ));
        assert!(!is_allowed_track_url(
            "https://www.youtube.com:8443/watch?v=id"
        ));
        assert!(!is_safe_https_url(&format!(
            "https://www.youtube.com/{}",
            "x".repeat(16 * 1024)
        )));
    }

    #[test]
    fn origin_comparison_includes_effective_port() {
        assert!(same_url_origin(
            "https://www.youtube.com/watch?v=id",
            "https://www.youtube.com:443/segment.ts",
        ));
        assert!(!same_url_origin(
            "https://www.youtube.com/watch?v=id",
            "https://www.youtube.com:8443/segment.ts",
        ));
    }
}
