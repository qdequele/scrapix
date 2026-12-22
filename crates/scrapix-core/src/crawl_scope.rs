//! Which documents of a Meilisearch index a crawl owns.
//!
//! Several crawls can write to one index (two saved configs, one for a blog
//! and one for docs, both into `my-crawl`). The Replace index strategy
//! deletes, after a crawl, the documents the crawl did not re-index. That
//! cleanup must only touch the crawl's own documents, never another crawl's.
//!
//! Every crawled document carries [`CRAWL_SCOPE_FIELD`]: a stable id derived
//! from the crawl's start URLs (scheme, a leading `www.`, the query, the
//! fragment and a trailing `/` ignored, order and duplicates ignored). Two
//! runs of the same config share it; two configs with different start URLs
//! do not. The cleanup deletes `_crawl_scope = <scope> AND _crawl_job_id !=
//! <job>`.
//!
//! Documents indexed before the field existed have no scope. For those the
//! cleanup falls back to [`CrawlScope::contains`]: a document whose `url`
//! lies under one of the start URLs (same host, path prefix on a `/`
//! boundary) is the crawl's.
//!
//! A run does not always tell whether a page is gone: a fetch can fail for
//! a passing reason. [`StalePages`] says which of the old documents the
//! cleanup may delete, and keeps those the run could not check.

use std::collections::{HashMap, HashSet};

use url::Url;
use uuid::Uuid;

/// Field holding the id of the crawl scope that indexed a document.
pub const CRAWL_SCOPE_FIELD: &str = "_crawl_scope";

/// Field holding the id of the crawl job that last indexed a document.
pub const CRAWL_JOB_ID_FIELD: &str = "_crawl_job_id";

/// Namespace of the UUID v5 scope ids (stable across releases: changing it
/// orphans every scoped document).
const SCOPE_NAMESPACE: Uuid = Uuid::from_bytes([
    0x5c, 0x72, 0x61, 0x70, 0x69, 0x78, 0x2d, 0x73, 0x63, 0x6f, 0x70, 0x65, 0x2d, 0x76, 0x31, 0x00,
]);

/// The pages a crawl owns: everything under its start URLs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrawlScope {
    id: String,
    /// `(host, path)` per start URL; host lowercase without `www.`, path
    /// without a trailing `/` (`""` for the root).
    prefixes: Vec<(String, String)>,
}

impl CrawlScope {
    /// Scope of a crawl started from `start_urls`. Unparsable URLs are
    /// ignored; with none left the scope contains nothing.
    pub fn from_start_urls<S: AsRef<str>>(start_urls: &[S]) -> Self {
        let mut prefixes: Vec<(String, String)> = start_urls
            .iter()
            .filter_map(|u| host_and_path(u.as_ref()))
            .collect();
        prefixes.sort();
        prefixes.dedup();
        let key = prefixes
            .iter()
            .map(|(h, p)| format!("{h}{p}"))
            .collect::<Vec<_>>()
            .join("\n");
        let id = Uuid::new_v5(&SCOPE_NAMESPACE, key.as_bytes())
            .simple()
            .to_string();
        Self { id, prefixes }
    }

    /// The value written to [`CRAWL_SCOPE_FIELD`].
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Whether `url` lies under one of the start URLs (any scheme).
    pub fn contains(&self, url: &str) -> bool {
        let Some((host, path)) = host_and_path(url) else {
            return false;
        };
        self.prefixes.iter().any(|(h, p)| {
            *h == host
                && (p.is_empty()
                    || path == *p
                    || path
                        .strip_prefix(p.as_str())
                        .is_some_and(|rest| rest.starts_with('/')))
        })
    }
}

/// `(host, path)` pages, looked up with or without the pages below them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct PageSet(HashMap<String, HashSet<String>>);

impl PageSet {
    /// False when `url` cannot be parsed.
    fn insert(&mut self, url: &str) -> bool {
        let Some((host, path)) = host_and_path(url) else {
            return false;
        };
        self.0.entry(host).or_default().insert(path);
        true
    }

    fn contains(&self, host: &str, path: &str) -> bool {
        self.0.get(host).is_some_and(|paths| paths.contains(path))
    }

    /// Whether the page, or a page whose path is a parent of it, is here.
    fn covers(&self, host: &str, path: &str) -> bool {
        let Some(paths) = self.0.get(host) else {
            return false;
        };
        let mut path = path;
        loop {
            if paths.contains(path) {
                return true;
            }
            match path.rfind('/') {
                Some(at) => path = path[..at].trim_end_matches('/'),
                None => return false,
            }
        }
    }
}

/// Which documents of earlier runs a Replace cleanup may delete, out of
/// those the run did not re-index. By default, all of them.
///
/// A document is deleted only when the run is sure of it: its page answered
/// 404 or 410, or no page led to it any more. A page that could not be
/// fetched keeps its document, and those below its address too: the links to
/// them could not be read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StalePages {
    /// Delete the documents of `gone` only.
    keep_unfound: bool,
    unreached: PageSet,
    refused: PageSet,
    /// Compared exactly, query included (scheme and fragment aside).
    gone: HashSet<String>,
}

impl StalePages {
    /// Keep the documents of a page that could not be fetched, and of the
    /// pages below it.
    pub fn keep_unreached(&mut self, url: &str) {
        if !self.unreached.insert(url) {
            self.keep_unfound = true;
        }
    }

    /// Keep the documents of a page that was fetched but not indexed.
    pub fn keep_refused(&mut self, url: &str) {
        if !self.refused.insert(url) {
            self.keep_unfound = true;
        }
    }

    /// The page no longer exists: its documents go, whatever else is kept.
    pub fn add_gone(&mut self, url: &str) {
        self.gone.insert(exact_page(url).to_string());
    }

    /// Keep the documents of every page the run did not find: it does not
    /// tell which ones are gone.
    pub fn keep_unfound(&mut self) {
        self.keep_unfound = true;
    }

    pub fn keeps_unfound(&self) -> bool {
        self.keep_unfound
    }

    /// Every document the run did not re-index is stale.
    pub fn is_everything(&self) -> bool {
        !self.keep_unfound && self.unreached.0.is_empty() && self.refused.0.is_empty()
    }

    /// No document may be deleted.
    pub fn is_nothing(&self) -> bool {
        self.keep_unfound && self.gone.is_empty()
    }

    /// Whether a document of `url` that the run did not re-index may be
    /// deleted.
    pub fn is_stale(&self, url: &str) -> bool {
        if self.gone.contains(exact_page(url)) {
            return true;
        }
        if self.keep_unfound {
            return false;
        }
        match host_and_path(url) {
            Some((host, path)) => {
                !self.unreached.covers(&host, &path) && !self.refused.contains(&host, &path)
            }
            // Not a page's address: nothing to compare.
            None => self.is_everything(),
        }
    }
}

/// `url` without its scheme and fragment.
fn exact_page(url: &str) -> &str {
    let url = without_http_scheme(url);
    url.split_once('#').map_or(url, |(page, _)| page)
}

/// `(host, path)` of an http(s) URL: host lowercase without a leading
/// `www.`, path without trailing `/`.
fn host_and_path(url: &str) -> Option<(String, String)> {
    let parsed = Url::parse(url.trim()).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host).to_string();
    let host = match parsed.port() {
        Some(port) => format!("{host}:{port}"),
        None => host,
    };
    let path = parsed.path().trim_end_matches('/').to_string();
    Some((host, path))
}

/// A URL with its `http:` / `https:` scheme removed (`//host/path`), so the
/// two schemes of one page compare equal. Other URLs are returned as is.
pub fn without_http_scheme(url: &str) -> &str {
    for scheme in ["https:", "http:"] {
        if url.len() >= scheme.len() && url[..scheme.len()].eq_ignore_ascii_case(scheme) {
            return &url[scheme.len()..];
        }
    }
    url
}

/// The URL to record for a page requested as `requested` and served from
/// `final_url` after redirects: `final_url`, except that a redirect from
/// `https` to `http` on the same host keeps `https`. Some sites (behind a
/// TLS proxy) redirect `https://h/x` to `http://h/x/`; without this every
/// page of an `https` crawl ends up indexed (and its links followed) as
/// `http`, next to the `https` copies.
pub fn keep_https(requested: &str, final_url: &str) -> String {
    let (Ok(req), Ok(mut fin)) = (Url::parse(requested), Url::parse(final_url)) else {
        return final_url.to_string();
    };
    if req.scheme() == "https"
        && fin.scheme() == "http"
        && req.host_str().map(str::to_ascii_lowercase)
            == fin.host_str().map(str::to_ascii_lowercase)
        && fin.set_scheme("https").is_ok()
    {
        // `http://h:80/` carries no port after the switch; an explicit
        // non-default port is kept as is.
        return fin.to_string();
    }
    final_url.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_failures_everything_is_stale() {
        let stale = StalePages::default();
        assert!(stale.is_everything() && !stale.is_nothing());
        assert!(stale.is_stale("https://a.test/x"));
    }

    #[test]
    fn an_unreached_page_keeps_its_documents_and_those_below_it() {
        let mut stale = StalePages::default();
        stale.keep_unreached("https://www.a.test/blog/?page=2");
        assert!(!stale.is_everything());
        for kept in [
            "http://a.test/blog",
            "https://a.test/blog/",
            "https://a.test/blog/2024/post",
        ] {
            assert!(!stale.is_stale(kept), "{kept}");
        }
        for deleted in [
            "https://a.test/blogging",
            "https://a.test/",
            "https://b.test/blog",
        ] {
            assert!(stale.is_stale(deleted), "{deleted}");
        }
        // A site whose home page is out of reach keeps everything.
        stale.keep_unreached("https://b.test/");
        assert!(!stale.is_stale("https://b.test/any/page"));
    }

    #[test]
    fn a_refused_page_keeps_its_own_documents_only() {
        let mut stale = StalePages::default();
        stale.keep_refused("https://a.test/docs");
        assert!(!stale.is_stale("https://a.test/docs/"));
        assert!(stale.is_stale("https://a.test/docs/old"));
    }

    #[test]
    fn a_gone_page_is_stale_whatever_is_kept() {
        let mut stale = StalePages::default();
        stale.keep_unreached("https://a.test/");
        stale.keep_unfound();
        assert!(stale.is_nothing());
        stale.add_gone("https://a.test/p?id=1");
        assert!(!stale.is_nothing());
        assert!(stale.is_stale("http://a.test/p?id=1#top"));
        assert!(!stale.is_stale("https://a.test/p?id=2"), "another page");
        assert!(!stale.is_stale("https://a.test/unfound"));
    }

    #[test]
    fn an_unreadable_address_keeps_everything() {
        let mut stale = StalePages::default();
        stale.keep_unreached("not a url");
        assert!(stale.is_nothing());
        let mut stale = StalePages::default();
        stale.keep_refused("https://a.test/x");
        assert!(!stale.is_stale("not a url"));
    }

    #[test]
    fn scope_id_is_stable_across_scheme_order_and_trailing_slash() {
        let a = CrawlScope::from_start_urls(&[
            "https://www.meilisearch.com/blog",
            "https://example.com/",
        ]);
        let b = CrawlScope::from_start_urls(&[
            "http://example.com",
            "https://meilisearch.com/blog/",
            "https://example.com",
        ]);
        assert_eq!(a.id(), b.id());
        assert_eq!(a.id().len(), 32);
    }

    #[test]
    fn different_start_urls_have_different_scopes() {
        let blog = CrawlScope::from_start_urls(&["https://www.meilisearch.com/blog"]);
        let docs = CrawlScope::from_start_urls(&["https://www.meilisearch.com/docs"]);
        assert_ne!(blog.id(), docs.id());
    }

    #[test]
    fn scope_id_is_pinned() {
        // Changing this id orphans every scoped document in production.
        let s = CrawlScope::from_start_urls(&["https://www.meilisearch.com/blog"]);
        assert_eq!(
            s.id(),
            Uuid::new_v5(&SCOPE_NAMESPACE, b"meilisearch.com/blog")
                .simple()
                .to_string()
        );
    }

    #[test]
    fn contains_matches_on_path_segment_boundaries() {
        let blog = CrawlScope::from_start_urls(&["https://www.meilisearch.com/blog"]);
        assert!(blog.contains("https://www.meilisearch.com/blog"));
        assert!(blog.contains("https://www.meilisearch.com/blog/"));
        assert!(blog.contains("http://meilisearch.com/blog/rag-vs-mcp"));
        assert!(blog.contains("https://www.meilisearch.com/blog/rag?x=1#h"));
        assert!(!blog.contains("https://www.meilisearch.com/blogging"));
        assert!(!blog.contains("https://www.meilisearch.com/docs/learn"));
        assert!(!blog.contains("https://blog.meilisearch.com/blog/x"));
        assert!(!blog.contains("not a url"));
    }

    #[test]
    fn root_start_url_contains_the_whole_host() {
        let s = CrawlScope::from_start_urls(&["https://quotes.toscrape.com"]);
        assert!(s.contains("http://quotes.toscrape.com/login"));
        assert!(s.contains("https://quotes.toscrape.com/"));
        assert!(!s.contains("https://toscrape.com/"));
    }

    #[test]
    fn empty_scope_contains_nothing() {
        let s = CrawlScope::from_start_urls::<&str>(&[]);
        assert!(!s.contains("https://a.test/"));
    }

    #[test]
    fn without_http_scheme_strips_either_scheme() {
        assert_eq!(without_http_scheme("https://a.test/x"), "//a.test/x");
        assert_eq!(without_http_scheme("http://a.test/x"), "//a.test/x");
        assert_eq!(without_http_scheme("HTTP://a.test/x"), "//a.test/x");
        assert_eq!(without_http_scheme("ftp://a.test/x"), "ftp://a.test/x");
    }

    #[test]
    fn keep_https_refuses_a_same_host_downgrade_only() {
        assert_eq!(
            keep_https(
                "https://quotes.toscrape.com/author/A",
                "http://quotes.toscrape.com/author/A/"
            ),
            "https://quotes.toscrape.com/author/A/"
        );
        // An upgrade is kept.
        assert_eq!(
            keep_https("http://a.test/x", "https://a.test/x"),
            "https://a.test/x"
        );
        // Another host is someone else's URL.
        assert_eq!(
            keep_https("https://a.test/x", "http://b.test/x"),
            "http://b.test/x"
        );
        assert_eq!(
            keep_https("https://a.test/", "https://a.test/y"),
            "https://a.test/y"
        );
    }
}
