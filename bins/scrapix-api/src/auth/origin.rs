//! The browser origins the engine trusts: the CORS allow list, which also
//! decides who may open a live stream with a session cookie.

use axum::http::{header::ORIGIN, HeaderMap, HeaderValue};

/// The built-in origins (local consoles, `https://meilisearch.com` and its
/// subdomains) plus the ones of `CORS_ORIGINS`. An entry is one exact origin:
/// there is no wildcard, `*` matches nothing.
#[derive(Clone, Debug, Default)]
pub(crate) struct AllowedOrigins {
    extra: Vec<HeaderValue>,
}

impl AllowedOrigins {
    pub(crate) fn from_env() -> Self {
        Self::parse(&std::env::var("CORS_ORIGINS").unwrap_or_default())
    }

    /// `list`: comma-separated origins.
    pub(crate) fn parse(list: &str) -> Self {
        Self {
            extra: list
                .split(',')
                .filter_map(|s| s.trim().parse().ok())
                .collect(),
        }
    }

    pub(crate) fn allows(&self, origin: &HeaderValue) -> bool {
        let origin_str = origin.to_str().unwrap_or("");
        // Always allow localhost dev
        if origin_str == "http://localhost:3001" || origin_str == "http://127.0.0.1:3001" {
            return true;
        }
        // Allow any *.meilisearch.com subdomain (https only)
        if let Some(host) = origin_str.strip_prefix("https://") {
            if host == "meilisearch.com" || host.ends_with(".meilisearch.com") {
                return true;
            }
        }
        // Allow explicitly configured origins
        self.extra.iter().any(|allowed| allowed == origin)
    }
}

/// A route a browser opens without being able to set headers. A session may
/// name its project in the query there, and nowhere else.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum StreamRoute {
    WebSocket,
    Sse,
}

impl StreamRoute {
    /// Whether a request carrying a session cookie may open this stream. The
    /// browser adds the cookie whichever site asks, and CORS does not cover
    /// WebSockets, so the site is checked here.
    pub(crate) fn may_use_session(self, headers: &HeaderMap, allowed: &AllowedOrigins) -> bool {
        match headers.get(ORIGIN) {
            // `null` is any sandboxed or local page, even when configured.
            Some(origin) => origin != "null" && allowed.allows(origin),
            // A browser always sends `Origin` on an upgrade.
            None if self == Self::WebSocket => false,
            // It leaves it out of a same-origin `EventSource`, and of the
            // requests whose answer the page cannot read.
            None => headers
                .get("Sec-Fetch-Site")
                .is_none_or(|site| site == "same-origin" || site == "none"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        pairs
            .iter()
            .map(|(k, v)| {
                (
                    k.parse::<axum::http::HeaderName>().unwrap(),
                    HeaderValue::from_static(v),
                )
            })
            .collect()
    }

    #[test]
    fn only_listed_origins_are_allowed() {
        let allowed = AllowedOrigins::parse("https://app.example.com, *,null");
        for origin in [
            "http://localhost:3001",
            "https://meilisearch.com",
            "https://lab.meilisearch.com",
            "https://app.example.com",
        ] {
            assert!(
                allowed.allows(&HeaderValue::from_static(origin)),
                "{origin}"
            );
        }
        for origin in [
            "https://evil.test",
            "http://lab.meilisearch.com",
            "https://evilmeilisearch.com",
            "https://lab.meilisearch.com.evil.test",
            "https://app.example.com.evil.test",
            "",
        ] {
            assert!(
                !allowed.allows(&HeaderValue::from_static(origin)),
                "{origin}"
            );
        }
    }

    #[test]
    fn a_session_opens_a_stream_from_a_listed_origin_only() {
        // Neither `*` nor `null` in the list opens it to every site.
        let allowed = AllowedOrigins::parse("*,null");
        let ok = |route: StreamRoute, pairs: &[(&'static str, &'static str)]| {
            route.may_use_session(&headers(pairs), &allowed)
        };
        for route in [StreamRoute::WebSocket, StreamRoute::Sse] {
            assert!(ok(route, &[("Origin", "https://lab.meilisearch.com")]));
            assert!(!ok(route, &[("Origin", "https://evil.test")]));
            assert!(!ok(route, &[("Origin", "null")]));
            assert!(!ok(route, &[("Sec-Fetch-Site", "cross-site")]));
            assert!(!ok(route, &[("Sec-Fetch-Site", "same-site")]));
        }
        assert!(!ok(StreamRoute::WebSocket, &[]));
        assert!(!ok(
            StreamRoute::WebSocket,
            &[("Sec-Fetch-Site", "same-origin")]
        ));
        assert!(ok(StreamRoute::Sse, &[]));
        assert!(ok(StreamRoute::Sse, &[("Sec-Fetch-Site", "same-origin")]));
    }
}
