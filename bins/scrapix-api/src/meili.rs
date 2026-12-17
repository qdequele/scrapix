//! Meilisearch connection targets and how the engine picks one.

use crate::ApiError;
use scrapix_core::MeilisearchConfig; // the crawl config's `meilisearch` block type

pub use scrapix_lab::MeiliTarget;

/// Compares two Meilisearch URLs ignoring a trailing slash.
pub fn same_url(a: &str, b: &str) -> bool {
    a.trim_end_matches('/') == b.trim_end_matches('/')
}

/// Resolves which Meilisearch instance a crawl/search/results request
/// should use, in standalone mode (env-configured) or hosted mode (the
/// project's one Meilisearch, from the Lab).
#[async_trait::async_trait]
pub(crate) trait MeilisearchResolver: Send + Sync {
    /// The default target for `project` (None when unauthenticated/standalone).
    async fn default_target(
        &self,
        project_id: Option<&str>,
    ) -> Result<Option<MeiliTarget>, ApiError>;
    /// A known target whose URL matches `url` (to recover its key); None if unknown.
    async fn target_for_url(
        &self,
        project_id: Option<&str>,
        url: &str,
    ) -> Result<Option<MeiliTarget>, ApiError>;
    /// Message for the 400 returned when a crawl has no target.
    fn missing_message(&self) -> &'static str;
    /// Message for the 400 returned when a crawl names a `meilisearch.url`
    /// that is not a known target. `Some` means only known targets are ever
    /// contacted (hosted: the project's Meilisearch, which the Lab vetted
    /// when it was added), with or without an `api_key`. `None` lets the crawl
    /// go on to any URL (standalone: the operator's own choice), without a
    /// key when none is given (an unsecured instance).
    fn unknown_url_message(&self) -> Option<&'static str>;

    /// Whether a job's Meilisearch must be one of the known targets: a URL
    /// a tenant typed is never contacted otherwise (SSRF: it could name a
    /// loopback or private service of the engine's host).
    fn only_known_urls(&self) -> bool {
        self.unknown_url_message().is_some()
    }
}

/// Standalone: the server's own `MEILISEARCH_URL` / `MEILISEARCH_API_KEY`.
pub struct EnvResolver(pub Option<MeiliTarget>);

#[async_trait::async_trait]
impl MeilisearchResolver for EnvResolver {
    async fn default_target(&self, _: Option<&str>) -> Result<Option<MeiliTarget>, ApiError> {
        Ok(self.0.clone())
    }
    async fn target_for_url(
        &self,
        _: Option<&str>,
        url: &str,
    ) -> Result<Option<MeiliTarget>, ApiError> {
        Ok(self.0.clone().filter(|t| same_url(&t.url, url)))
    }
    fn missing_message(&self) -> &'static str {
        "No Meilisearch configured: set MEILISEARCH_URL or pass meilisearch.url"
    }
    fn unknown_url_message(&self) -> Option<&'static str> {
        None
    }
}

/// Hosted: the project's one Meilisearch as the Lab reports it
/// (`GET /internal/projects/{id}/meilisearch`), and nothing else: a
/// tenant's crawl never lands in the operator's Meilisearch, nor in an
/// instance of another project.
pub(crate) struct LabMeilisearchResolver {
    pub(crate) lab: std::sync::Arc<crate::lab_client::LabClient>,
}

fn lab_err(e: crate::lab_client::LabError) -> ApiError {
    crate::lab_client::log_lab_error(&e, "Meilisearch lookup");
    ApiError::new(
        "Meilisearch configuration unavailable, retry shortly",
        "service_unavailable",
    )
    .with_retry_after(5)
}

#[async_trait::async_trait]
impl MeilisearchResolver for LabMeilisearchResolver {
    async fn default_target(
        &self,
        project_id: Option<&str>,
    ) -> Result<Option<MeiliTarget>, ApiError> {
        let Some(project) = project_id else {
            return Ok(None);
        };
        self.lab.meilisearch(project).await.map_err(lab_err)
    }
    /// The project's Meilisearch when `url` is its URL; any other URL is
    /// unknown (a project has exactly one Meilisearch).
    async fn target_for_url(
        &self,
        project_id: Option<&str>,
        url: &str,
    ) -> Result<Option<MeiliTarget>, ApiError> {
        Ok(self
            .default_target(project_id)
            .await?
            .filter(|t| same_url(&t.url, url)))
    }
    fn missing_message(&self) -> &'static str {
        "This project has no Meilisearch: add one to the project in the Lab."
    }
    fn unknown_url_message(&self) -> Option<&'static str> {
        Some(
            "meilisearch.url is not this project's Meilisearch: a hosted crawl \
             indexes into its project's Meilisearch, so leave meilisearch.url \
             out (or name that instance)",
        )
    }
}

/// A crawl's own `meilisearch` block wins; else the resolver's default;
/// else a 400. A block with a `url` but no `api_key` gets the key of the
/// known target at that URL (hosted: the project's Meilisearch, from the
/// Lab).
///
/// Hosted ([`MeilisearchResolver::only_known_urls`]), the `url` must be the
/// project's Meilisearch even when the block carries its own `api_key`: the
/// engine's workers and API connect to it, so an arbitrary URL would let a
/// tenant reach the loopback or private services of the engine's host
/// (SSRF), or another project's instance. The Lab vets an instance's URL
/// when it is added. Standalone, any URL goes (the operator's own).
pub(crate) async fn resolve_crawl_meilisearch(
    resolver: &dyn MeilisearchResolver,
    project_id: Option<&str>,
    mut cfg: MeilisearchConfig,
) -> Result<MeilisearchConfig, ApiError> {
    if !cfg.url.is_empty() {
        if !cfg.api_key.is_empty() && !resolver.only_known_urls() {
            return Ok(cfg);
        }
        match resolver.target_for_url(project_id, &cfg.url).await? {
            Some(target) => {
                if cfg.api_key.is_empty() {
                    cfg.api_key = target.api_key.unwrap_or_default();
                }
                if resolver.only_known_urls() {
                    // The instance's own URL, as the Lab vetted it.
                    cfg.url = target.url;
                }
            }
            None => {
                if let Some(msg) = resolver.unknown_url_message() {
                    return Err(ApiError::new(msg, "validation_error"));
                }
            }
        }
        return Ok(cfg);
    }
    let target = resolver
        .default_target(project_id)
        .await?
        .ok_or_else(|| ApiError::new(resolver.missing_message(), "validation_error"))?;
    cfg.url = target.url;
    cfg.api_key = target.api_key.unwrap_or_default();
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(url: &str, key: Option<&str>) -> MeiliTarget {
        MeiliTarget {
            url: url.into(),
            api_key: key.map(Into::into),
        }
    }

    #[tokio::test]
    async fn env_resolver_default_and_url_match() {
        let r = EnvResolver(Some(t("http://m:7700", Some("k"))));
        assert_eq!(
            r.default_target(None).await.unwrap(),
            Some(t("http://m:7700", Some("k")))
        );
        assert_eq!(
            r.target_for_url(None, "http://m:7700/").await.unwrap(),
            Some(t("http://m:7700", Some("k")))
        );
        assert_eq!(
            r.target_for_url(None, "http://other:7700").await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn env_resolver_without_env_has_no_target() {
        let r = EnvResolver(None);
        assert_eq!(r.default_target(None).await.unwrap(), None);
        assert!(r.missing_message().contains("MEILISEARCH_URL"));
    }

    #[tokio::test]
    async fn request_block_wins_over_default() {
        let r = EnvResolver(Some(t("http://env:7700", Some("envkey"))));
        let cfg = scrapix_core::MeilisearchConfig {
            url: "http://req:7700".into(),
            api_key: "reqkey".into(),
            ..Default::default()
        };
        let out = resolve_crawl_meilisearch(&r, None, cfg).await.unwrap();
        assert_eq!(
            (out.url.as_str(), out.api_key.as_str()),
            ("http://req:7700", "reqkey")
        );
    }

    #[tokio::test]
    async fn empty_request_block_uses_default_else_400() {
        let r = EnvResolver(Some(t("http://env:7700", None)));
        let out = resolve_crawl_meilisearch(&r, None, Default::default())
            .await
            .unwrap();
        assert_eq!(out.url, "http://env:7700");
        assert_eq!(out.api_key, "");
        let err = resolve_crawl_meilisearch(&EnvResolver(None), None, Default::default())
            .await
            .unwrap_err();
        assert_eq!(err.code, "validation_error");
    }

    #[tokio::test]
    async fn hosted_resolver_never_falls_back_to_the_operator_server() {
        use crate::lab_client::{
            testing::{FakeLab, INSTANCE_ID, SECRET},
            LabClient,
        };
        let lab = FakeLab::start().await;
        let project = "11111111-1111-1111-1111-111111111111";
        lab.set_meilisearch(project, Some("http://m:7700"), "k");
        let r = LabMeilisearchResolver {
            lab: std::sync::Arc::new(LabClient::new(&lab.url, INSTANCE_ID, SECRET)),
        };
        assert_eq!(
            r.default_target(Some(project)).await.unwrap().unwrap().url,
            "http://m:7700"
        );
        assert_eq!(r.default_target(None).await.unwrap(), None);
        assert_eq!(
            r.target_for_url(Some(project), "http://ops:7700/")
                .await
                .unwrap(),
            None,
            "a URL that is not the project's is unknown"
        );
        assert_eq!(
            r.target_for_url(None, "http://ops:7700").await.unwrap(),
            None
        );
        let other = "22222222-2222-2222-2222-222222222222";
        assert_eq!(
            r.default_target(Some(other)).await.unwrap(),
            None,
            "no target, no fallback"
        );
        let err = resolve_crawl_meilisearch(&r, Some(other), Default::default())
            .await
            .unwrap_err();
        assert_eq!(err.code, "validation_error");
        assert!(err.error.contains("no Meilisearch"), "{}", err.error);
        lab.set_down(true);
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        let third = "33333333-3333-3333-3333-333333333333";
        let err = r.default_target(Some(third)).await.unwrap_err();
        let resp = axum::response::IntoResponse::into_response(err);
        assert_eq!(resp.status(), 503);
        assert_eq!(resp.headers().get("retry-after").unwrap(), "5");
    }

    /// A hosted crawl's `meilisearch` block, against a project whose
    /// Meilisearch is `http://m:7700`; another project's is `http://b:7700`.
    #[tokio::test]
    async fn hosted_crawl_indexes_into_its_projects_meilisearch() {
        use crate::lab_client::{
            testing::{FakeLab, INSTANCE_ID, SECRET},
            LabClient,
        };
        let lab = FakeLab::start().await;
        let project = "11111111-1111-1111-1111-111111111111";
        let other = "22222222-2222-2222-2222-222222222222";
        lab.set_meilisearch(project, Some("http://m:7700"), "dkey");
        lab.set_meilisearch(other, Some("http://b:7700"), "bkey");
        let r = LabMeilisearchResolver {
            lab: std::sync::Arc::new(LabClient::new(&lab.url, INSTANCE_ID, SECRET)),
        };
        let block = |url: &str, key: &str| scrapix_core::MeilisearchConfig {
            url: url.into(),
            api_key: key.into(),
            ..Default::default()
        };
        let pair = |c: &scrapix_core::MeilisearchConfig| (c.url.clone(), c.api_key.clone());

        // No URL: the project's Meilisearch.
        let out = resolve_crawl_meilisearch(&r, Some(project), Default::default())
            .await
            .unwrap();
        assert_eq!(pair(&out), ("http://m:7700".into(), "dkey".into()));

        // The project's own URL: its key unless the block brings one.
        let out = resolve_crawl_meilisearch(&r, Some(project), block("http://m:7700/", ""))
            .await
            .unwrap();
        assert_eq!(pair(&out), ("http://m:7700".into(), "dkey".into()));
        let out = resolve_crawl_meilisearch(&r, Some(project), block("http://m:7700", "mine"))
            .await
            .unwrap();
        assert_eq!(pair(&out), ("http://m:7700".into(), "mine".into()));

        // Anything else is refused up front, with or without a key:
        // another project's instance of the same team included, and
        // whatever the tenant typed (SSRF: loopback, metadata service).
        for url in [
            "http://b:7700",
            "http://own:7700",
            "http://127.0.0.1:7700",
            "http://127.0.0.1:8080/health?x=",
            "http://169.254.169.254",
        ] {
            for key in ["mine", ""] {
                let err = resolve_crawl_meilisearch(&r, Some(project), block(url, key))
                    .await
                    .unwrap_err();
                assert_eq!(err.code, "validation_error", "{url}");
                assert!(err.error.contains("meilisearch.url"), "{}", err.error);
            }
        }
    }

    #[tokio::test]
    async fn standalone_url_without_key_uses_env_key_or_goes_keyless() {
        let r = EnvResolver(Some(t("http://env:7700", Some("envkey"))));
        let block = |url: &str| scrapix_core::MeilisearchConfig {
            url: url.into(),
            ..Default::default()
        };
        let out = resolve_crawl_meilisearch(&r, None, block("http://env:7700/"))
            .await
            .unwrap();
        assert_eq!(out.api_key, "envkey");
        // A self-hoster's unsecured instance stays reachable without a key.
        let out = resolve_crawl_meilisearch(&r, None, block("http://other:7700"))
            .await
            .unwrap();
        assert_eq!(
            (out.url.as_str(), out.api_key.as_str()),
            ("http://other:7700", "")
        );
    }

    #[test]
    fn same_url_ignores_trailing_slash() {
        assert!(same_url("http://a:1/", "http://a:1"));
        assert!(!same_url("http://a:1", "http://b:1"));
    }
}
