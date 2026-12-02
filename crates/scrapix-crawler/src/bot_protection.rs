//! Recognises a bot-protection refusal in an error response.
//!
//! Sites behind DataDome, Cloudflare and the like answer a crawler with a
//! 403 (or 429/503) challenge page instead of the content. Nothing here
//! tries to get past it: the point is to say *why* the page failed, so the
//! user knows to ask the site's owner to allowlist the crawler rather than
//! read a bare "HTTP 403".

use std::collections::HashMap;
use std::fmt;

/// How much of the body is searched for a vendor's marker: challenge pages
/// are small and carry their markers near the top.
const BODY_SCAN_BYTES: usize = 64 * 1024;

/// The bot-protection product that refused a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BotProtection {
    DataDome,
    Cloudflare,
    PerimeterX,
    Imperva,
    Akamai,
    AwsWaf,
}

impl BotProtection {
    /// The product's name, as shown to users.
    pub fn name(self) -> &'static str {
        match self {
            Self::DataDome => "DataDome",
            Self::Cloudflare => "Cloudflare",
            Self::PerimeterX => "HUMAN (PerimeterX)",
            Self::Imperva => "Imperva",
            Self::Akamai => "Akamai",
            Self::AwsWaf => "AWS WAF",
        }
    }

    /// Why a fetch that got `status` failed, for an error message or a job
    /// event: `HTTP 403: blocked by DataDome bot protection. …`.
    pub fn describe(self, status: u16) -> String {
        format!(
            "HTTP {status}: blocked by {} bot protection. The site refuses automated access: \
             ask its owner to allowlist the crawler",
            self.name()
        )
    }
}

impl fmt::Display for BotProtection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// The bot protection that refused this response, if one is recognised.
///
/// Only error responses (4xx/5xx) are looked at: a protected site that
/// serves the page is not blocking anything. `headers` may use any case.
pub fn detect(status: u16, headers: &HashMap<String, String>, body: &str) -> Option<BotProtection> {
    if status < 400 {
        return None;
    }
    let header = |name: &str| {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    };
    let body = {
        let mut end = body.len().min(BODY_SCAN_BYTES);
        while !body.is_char_boundary(end) {
            end -= 1;
        }
        &body[..end]
    };

    if header("x-datadome").is_some()
        || header("x-dd-b").is_some()
        || body.contains("captcha-delivery.com")
    {
        return Some(BotProtection::DataDome);
    }
    if header("cf-mitigated").is_some_and(|v| v.eq_ignore_ascii_case("challenge"))
        || body.contains("/cdn-cgi/challenge-platform/")
    {
        return Some(BotProtection::Cloudflare);
    }
    if header("x-amzn-waf-action").is_some() {
        return Some(BotProtection::AwsWaf);
    }
    if body.contains("px-captcha") || body.contains("_pxAppId") {
        return Some(BotProtection::PerimeterX);
    }
    if body.contains("_Incapsula_Resource") || body.contains("Incapsula incident ID") {
        return Some(BotProtection::Imperva);
    }
    if body.contains("errors.edgesuite.net") {
        return Some(BotProtection::Akamai);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn datadome_by_header() {
        let h = headers(&[("x-datadome", "protected"), ("server", "cloudflare")]);
        assert_eq!(detect(403, &h, ""), Some(BotProtection::DataDome));
        let h = headers(&[("X-DataDome", "protected")]);
        assert_eq!(detect(403, &h, ""), Some(BotProtection::DataDome));
    }

    #[test]
    fn datadome_by_challenge_body() {
        let body = r#"<html><body><p id="cmsg">Please enable JS and disable any ad blocker</p>
            <script src="https://ct.captcha-delivery.com/i.js"></script></body></html>"#;
        assert_eq!(
            detect(403, &HashMap::new(), body),
            Some(BotProtection::DataDome)
        );
    }

    #[test]
    fn cloudflare_challenge() {
        let h = headers(&[("cf-mitigated", "challenge")]);
        assert_eq!(detect(403, &h, ""), Some(BotProtection::Cloudflare));
        let body = r#"<title>Just a moment...</title><script src="/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1"></script>"#;
        assert_eq!(
            detect(503, &HashMap::new(), body),
            Some(BotProtection::Cloudflare)
        );
    }

    #[test]
    fn other_vendors() {
        let none = HashMap::new();
        assert_eq!(
            detect(403, &headers(&[("x-amzn-waf-action", "captcha")]), ""),
            Some(BotProtection::AwsWaf)
        );
        assert_eq!(
            detect(403, &none, r#"<div id="px-captcha"></div>"#),
            Some(BotProtection::PerimeterX)
        );
        assert_eq!(
            detect(403, &none, r#"<script src="/_Incapsula_Resource?x=1">"#),
            Some(BotProtection::Imperva)
        );
        assert_eq!(
            detect(
                403,
                &none,
                "Access Denied https://errors.edgesuite.net/18.abc"
            ),
            Some(BotProtection::Akamai)
        );
    }

    #[test]
    fn a_plain_error_is_not_a_block() {
        // A site served through Cloudflare that just answers 403/404.
        let h = headers(&[("server", "cloudflare"), ("cf-ray", "abc-CDG")]);
        assert_eq!(detect(403, &h, "<h1>Forbidden</h1>"), None);
        assert_eq!(detect(404, &h, "<h1>Not found</h1>"), None);
    }

    #[test]
    fn a_page_that_was_served_is_not_a_block() {
        // DataDome sets its header on the pages it lets through too.
        let h = headers(&[("x-datadome", "protected")]);
        assert_eq!(detect(200, &h, "<h1>Welcome</h1>"), None);
    }

    #[test]
    fn a_marker_past_the_scanned_prefix_is_ignored_without_panicking() {
        let mut body = "é".repeat(BODY_SCAN_BYTES);
        body.push_str("captcha-delivery.com");
        assert_eq!(detect(403, &HashMap::new(), &body), None);
    }

    #[test]
    fn describe_names_the_vendor_and_status() {
        let msg = BotProtection::DataDome.describe(403);
        assert!(msg.starts_with("HTTP 403: blocked by DataDome bot protection"));
    }
}
