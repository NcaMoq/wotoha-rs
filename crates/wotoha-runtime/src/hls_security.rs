use reqwest::header::HeaderMap;
use songbird::input::AudioStreamError;
use wotoha_core::url::{is_allowed_prepared_url, same_url_origin, summarize_url_for_logs};

pub fn validate_provider_url(provider_id: &str, raw_url: &str) -> Result<(), AudioStreamError> {
    if is_allowed_prepared_url(provider_id, raw_url) {
        Ok(())
    } else {
        Err(AudioStreamError::Fail(
            format!(
                "unsafe HLS child target for provider {provider_id}: {}",
                summarize_url_for_logs(raw_url)
            )
            .into(),
        ))
    }
}

pub fn is_allowed_provider_redirect(
    provider_id: &str,
    origin_url: Option<&str>,
    target_url: &str,
) -> bool {
    is_allowed_prepared_url(provider_id, target_url)
        && (provider_id != "niconico"
            || origin_url.is_some_and(|origin| same_url_origin(origin, target_url)))
}

pub fn filtered_headers(origin_url: &str, target_url: &str, headers: &HeaderMap) -> HeaderMap {
    if same_url_origin(origin_url, target_url) {
        return headers.clone();
    }

    let mut filtered = HeaderMap::new();
    for (name, value) in headers.iter() {
        if allows_cross_host_header(name.as_str()) {
            filtered.insert(name.clone(), value.clone());
        }
    }
    filtered
}

fn allows_cross_host_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "accept" | "accept-language" | "origin" | "referer" | "user-agent"
    )
}

#[cfg(test)]
mod tests {
    use super::{filtered_headers, is_allowed_provider_redirect, validate_provider_url};
    use reqwest::header::{COOKIE, HeaderMap, HeaderValue, ORIGIN, USER_AGENT};

    #[test]
    fn rejects_disallowed_provider_child_urls() {
        let error = validate_provider_url("niconico", "https://example.com/segment.ts");
        assert!(error.is_err());
    }

    #[test]
    fn strips_sensitive_headers_on_cross_host_requests() {
        let mut headers = HeaderMap::new();
        headers.insert(COOKIE, HeaderValue::from_static("user_session=secret"));
        headers.insert(USER_AGENT, HeaderValue::from_static("Mozilla/5.0"));
        headers.insert(ORIGIN, HeaderValue::from_static("https://www.youtube.com"));

        let filtered = filtered_headers(
            "https://www.nicovideo.jp/watch/sm9",
            "https://asset.domand.nicovideo.jp/segment.ts",
            &headers,
        );

        assert!(!filtered.contains_key(COOKIE));
        assert_eq!(
            filtered
                .get(USER_AGENT)
                .and_then(|value| value.to_str().ok()),
            Some("Mozilla/5.0")
        );
        assert_eq!(
            filtered.get(ORIGIN).and_then(|value| value.to_str().ok()),
            Some("https://www.youtube.com")
        );
    }

    #[test]
    fn niconico_cookie_is_not_sent_to_an_absolute_cross_origin_child_uri() {
        let mut headers = HeaderMap::new();
        headers.insert(COOKIE, HeaderValue::from_static("sid=fixture"));

        let filtered = filtered_headers(
            "https://delivery.domand.nicovideo.jp/audio.m3u8",
            "https://asset.domand.nicovideo.jp/segment.ts",
            &headers,
        );

        assert!(!filtered.contains_key(COOKIE));
    }

    #[test]
    fn strips_sensitive_headers_when_only_the_port_changes() {
        let mut headers = HeaderMap::new();
        headers.insert(COOKIE, HeaderValue::from_static("user_session=secret"));
        headers.insert(USER_AGENT, HeaderValue::from_static("Mozilla/5.0"));

        let filtered = filtered_headers(
            "https://www.youtube.com/watch?v=id",
            "https://www.youtube.com:8443/segment.ts",
            &headers,
        );

        assert!(!filtered.contains_key(COOKIE));
        assert_eq!(
            filtered
                .get(USER_AGENT)
                .and_then(|value| value.to_str().ok()),
            Some("Mozilla/5.0")
        );
    }

    #[test]
    fn niconico_redirects_cannot_change_origin() {
        assert!(is_allowed_provider_redirect(
            "niconico",
            Some("https://delivery.domand.nicovideo.jp/video.m3u8"),
            "https://delivery.domand.nicovideo.jp/redirected.m3u8",
        ));
        assert!(!is_allowed_provider_redirect(
            "niconico",
            Some("https://delivery.domand.nicovideo.jp/video.m3u8"),
            "https://asset.domand.nicovideo.jp/video.m3u8",
        ));
        assert!(!is_allowed_provider_redirect(
            "niconico",
            Some("https://delivery.domand.nicovideo.jp/video.m3u8"),
            "https://example.net/video.m3u8",
        ));
    }

    #[test]
    fn retains_headers_for_the_same_origin_including_explicit_default_port() {
        let mut headers = HeaderMap::new();
        headers.insert(COOKIE, HeaderValue::from_static("user_session=secret"));

        let filtered = filtered_headers(
            "https://www.youtube.com/watch?v=id",
            "https://www.youtube.com:443/segment.ts",
            &headers,
        );

        assert!(filtered.contains_key(COOKIE));
    }
}
