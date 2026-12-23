//! The domain a URL belongs to: what politeness is applied to.

use url::Url;

/// Extract domain from a URL
pub fn extract_domain(url: &str) -> String {
    match Url::parse(url) {
        Ok(parsed) => parsed
            .host_str()
            .map(|s| s.to_string())
            .unwrap_or_else(|| url.to_string()),
        Err(_) => {
            // Try to extract domain from malformed URL
            let url = url
                .trim_start_matches("http://")
                .trim_start_matches("https://");
            url.split('/').next().unwrap_or(url).to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_domain() {
        assert_eq!(extract_domain("https://example.com/page"), "example.com");
        assert_eq!(
            extract_domain("http://sub.example.com/page"),
            "sub.example.com"
        );
        assert_eq!(
            extract_domain("https://example.com:8080/page"),
            "example.com"
        );
    }
}
