use url::Url;
use wotoha_core::url::is_safe_https_url;

/// Normalize a permanent media page URL without network access.
///
/// This deliberately does not accept provider stream/CDN URLs. Those URLs can
/// contain short-lived signatures and are represented by `PreparedSource`, not
/// by the telemetry page URL fields.
pub fn normalize_page_url(raw: &str) -> Option<String> {
    if raw.len() > 16 * 1024 || !is_safe_https_url(raw) {
        return None;
    }
    let mut url = Url::parse(raw).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    let service = service_for_host(&host);
    if is_temporary_media_host(&host) || is_media_file_path(url.path()) {
        return None;
    }

    match service {
        Some("youtube") if host == "youtu.be" => {
            let video_id = url.path_segments()?.find(|segment| !segment.is_empty())?;
            let mut normalized = Url::parse("https://www.youtube.com/watch").ok()?;
            normalized.query_pairs_mut().append_pair("v", video_id);
            let keep = retained_query(&url, service);
            for (key, value) in keep {
                if key != "v" {
                    normalized.query_pairs_mut().append_pair(&key, &value);
                }
            }
            url = normalized;
        }
        Some("youtube") => {
            url.set_host(Some("www.youtube.com")).ok()?;
        }
        Some("soundcloud")
            if matches!(host.as_str(), "www.soundcloud.com" | "m.soundcloud.com") =>
        {
            url.set_host(Some("soundcloud.com")).ok()?;
        }
        Some("x") => {
            url.set_host(Some("x.com")).ok()?;
        }
        Some("vimeo") => {
            url.set_host(Some("vimeo.com")).ok()?;
        }
        Some("twitch") => {
            url.set_host(Some("www.twitch.tv")).ok()?;
        }
        _ => {}
    }

    if service == Some("youtube") && url.path() == "/watch" {
        let query = retained_query(&url, service);
        if !query.iter().any(|(key, _)| key == "v" || key == "list") {
            return None;
        }
    }

    let query = retained_query(&url, service);
    url.set_fragment(None);
    url.set_query(None);
    if !query.is_empty() {
        let mut pairs = url.query_pairs_mut();
        for (key, value) in query {
            pairs.append_pair(&key, &value);
        }
    }
    Some(url.to_string())
}

/// Normalize a public page only when its host belongs to a supported service.
/// `normalize_page_url` also preserves safe unknown hosts for existing
/// telemetry, while session history publishes links only for known services.
pub fn normalize_known_page_url(raw: &str) -> Option<String> {
    let url = Url::parse(raw).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    service_for_host(&host)?;
    normalize_page_url(raw)
}

fn service_for_host(host: &str) -> Option<&'static str> {
    if host == "youtu.be" || host == "youtube.com" || host.ends_with(".youtube.com") {
        Some("youtube")
    } else if host == "soundcloud.com" || host.ends_with(".soundcloud.com") {
        Some("soundcloud")
    } else if host == "spotify.com" || host.ends_with(".spotify.com") || host == "spotify.link" {
        Some("spotify")
    } else if host == "music.apple.com" {
        Some("apple_music")
    } else if host == "bandcamp.com" || host.ends_with(".bandcamp.com") {
        Some("bandcamp")
    } else if host == "x.com"
        || host.ends_with(".x.com")
        || host == "twitter.com"
        || host.ends_with(".twitter.com")
    {
        Some("x")
    } else if host == "vimeo.com" || host.ends_with(".vimeo.com") {
        Some("vimeo")
    } else if host == "twitch.tv" || host.ends_with(".twitch.tv") {
        Some("twitch")
    } else if host == "nicovideo.jp" || host.ends_with(".nicovideo.jp") || host == "nico.ms" {
        Some("niconico")
    } else {
        None
    }
}

fn is_temporary_media_host(host: &str) -> bool {
    host == "cdn.discordapp.com"
        || host == "media.discordapp.net"
        || host == "googlevideo.com"
        || host.ends_with(".googlevideo.com")
        || host == "sndcdn.com"
        || host.ends_with(".sndcdn.com")
        || host == "media-streaming.soundcloud.cloud"
        || host == "video.twimg.com"
        || host == "bcbits.com"
        || host.ends_with(".bcbits.com")
        || host == "vod-progressive.akamaized.net"
        || host == "vod-adaptive.akamaized.net"
        || host.ends_with(".vimeocdn.com")
        || host == "usher.ttvnw.net"
        || host.ends_with(".ttvnw.net")
        || host == "domand.nicovideo.jp"
        || host.ends_with(".domand.nicovideo.jp")
        || host == "dmc.nico"
        || host.ends_with(".dmc.nico")
        || host.ends_with(".nimg.jp")
}

fn is_media_file_path(path: &str) -> bool {
    let path = path.to_ascii_lowercase();
    [".m3u8", ".mp3", ".m4a", ".mp4", ".aac", ".ts", ".webm"]
        .iter()
        .any(|extension| path.ends_with(extension))
}

fn retained_query(url: &Url, service: Option<&str>) -> Vec<(String, String)> {
    url.query_pairs()
        .filter_map(|(key, value)| {
            let normalized = key.to_ascii_lowercase();
            if is_sensitive_query_key(&normalized) || is_generic_tracker(&normalized) {
                return None;
            }
            let retain = match service {
                Some("youtube") => {
                    matches!(normalized.as_str(), "v" | "list" | "index" | "start_radio")
                }
                Some("apple_music") => normalized == "i",
                Some("soundcloud") => normalized == "in",
                Some("vimeo") => normalized == "h",
                Some("x" | "twitch") => false,
                Some("spotify" | "bandcamp" | "niconico") => !is_known_tracker(&normalized),
                None => true,
                _ => true,
            };
            retain.then(|| (key.into_owned(), value.into_owned()))
        })
        .collect()
}

fn is_sensitive_query_key(key: &str) -> bool {
    matches!(
        key,
        "token"
            | "access_token"
            | "refresh_token"
            | "oauth_token"
            | "client_secret"
            | "auth"
            | "auth_key"
            | "signature"
            | "sig"
            | "key"
            | "secret"
            | "credential"
            | "policy"
            | "jwt"
            | "hdnea"
            | "expires"
            | "exp"
            | "download_token"
            | "secret_token"
    ) || key.starts_with("x-amz-")
        || key.starts_with("x-goog-")
        || key.starts_with("x-ms-")
}

fn is_generic_tracker(key: &str) -> bool {
    key.starts_with("utm_") || matches!(key, "fbclid" | "gclid" | "mc_cid" | "mc_eid" | "igshid")
}

fn is_known_tracker(key: &str) -> bool {
    matches!(
        key,
        "si" | "feature" | "ref" | "ref_src" | "app" | "ls" | "itsct" | "itscg" | "uo" | "campaign"
    )
}

#[cfg(test)]
mod tests {
    use super::normalize_page_url;

    #[test]
    fn normalizes_youtube_without_dropping_video_or_playlist_identity() {
        assert_eq!(
            normalize_page_url(
                "https://m.youtube.com/watch?v=video-id&list=playlist-id&index=3&si=share&utm_source=chat"
            ),
            Some("https://www.youtube.com/watch?v=video-id&list=playlist-id&index=3".to_owned())
        );
        assert_eq!(
            normalize_page_url("https://youtu.be/video-id?list=playlist-id&si=share"),
            Some("https://www.youtube.com/watch?v=video-id&list=playlist-id".to_owned())
        );
        assert_eq!(
            normalize_page_url(
                "https://www.youtube.com/playlist?list=playlist-id&utm_medium=social"
            ),
            Some("https://www.youtube.com/playlist?list=playlist-id".to_owned())
        );
    }

    #[test]
    fn never_keeps_signed_discord_attachment_urls() {
        for name in ["a.mp3", "a.ogg", "a.flac", "a.wav", "voice"] {
            for host in ["cdn.discordapp.com", "media.discordapp.net"] {
                let url = format!("https://{host}/attachments/1/2/{name}?ex=1&is=2&hm=secret");
                assert_eq!(normalize_page_url(&url), None, "{url}");
            }
        }
    }

    #[test]
    fn applies_service_specific_tracking_rules() {
        assert_eq!(
            normalize_page_url(
                "https://open.spotify.com/track/track-id?si=share&utm_campaign=campaign&context=playlist%3Aplaylist-id"
            ),
            Some(
                "https://open.spotify.com/track/track-id?context=playlist%3Aplaylist-id".to_owned()
            )
        );
        assert_eq!(
            normalize_page_url(
                "https://music.apple.com/us/album/title/album-id?i=track-id&ls=1&app=music&utm_source=copy"
            ),
            Some("https://music.apple.com/us/album/title/album-id?i=track-id".to_owned())
        );
        assert_eq!(
            normalize_page_url(
                "https://www.soundcloud.com/artist/track?si=share&in=artist/sets/set-id&secret_token=private&utm_source=copy"
            ),
            Some("https://soundcloud.com/artist/track?in=artist%2Fsets%2Fset-id".to_owned())
        );
        assert_eq!(
            normalize_page_url("https://vimeo.com/12345?h=private-page-id&utm_source=copy"),
            Some("https://vimeo.com/12345?h=private-page-id".to_owned())
        );
    }

    #[test]
    fn normalizes_bandcamp_niconico_twitch_and_x_pages() {
        assert_eq!(
            normalize_page_url(
                "https://artist.bandcamp.com/track/song?from=discover&ref=fan&utm_source=copy"
            ),
            Some("https://artist.bandcamp.com/track/song?from=discover".to_owned())
        );
        assert_eq!(
            normalize_page_url(
                "https://www.nicovideo.jp/watch/sm123?from=extension&ref=share&utm_campaign=copy"
            ),
            Some("https://www.nicovideo.jp/watch/sm123?from=extension".to_owned())
        );
        assert_eq!(
            normalize_page_url("https://twitch.tv/streamer/clip/name?filter=clips&range=7d"),
            Some("https://www.twitch.tv/streamer/clip/name".to_owned())
        );
        assert_eq!(
            normalize_page_url("https://twitter.com/artist/status/123?s=20&t=share"),
            Some("https://x.com/artist/status/123".to_owned())
        );
    }

    #[test]
    fn unknown_services_keep_unrecognized_parameters_but_drop_trackers_and_secrets() {
        assert_eq!(
            normalize_page_url(
                "https://media.example.test/watch?id=42&required=keep&utm_source=mail&token=secret"
            ),
            Some("https://media.example.test/watch?id=42&required=keep".to_owned())
        );
        assert_eq!(
            normalize_page_url("https://example.test/watch?si=possibly-required"),
            Some("https://example.test/watch?si=possibly-required".to_owned())
        );
    }

    #[test]
    fn rejects_stream_urls_credentials_and_non_https_urls() {
        assert_eq!(
            normalize_page_url("https://rr1.googlevideo.com/videoplayback?token=private"),
            None
        );
        assert_eq!(
            normalize_page_url("https://cf-media.sndcdn.com/stream.mp3?signature=private"),
            None
        );
        assert_eq!(
            normalize_page_url("https://user:password@example.test/track"),
            None
        );
        assert_eq!(normalize_page_url("http://example.test/track"), None);
    }

    #[test]
    fn normalization_is_idempotent_and_request_and_source_urls_can_differ() {
        let request = "https://open.spotify.com/track/track-id?si=tracking";
        let normalized = normalize_page_url(request).unwrap();
        assert_eq!(
            normalize_page_url(&normalized).as_deref(),
            Some(normalized.as_str())
        );
        assert_eq!(
            normalize_page_url("https://youtube.com/watch?v=video-id"),
            Some("https://www.youtube.com/watch?v=video-id".to_owned())
        );
    }
}
