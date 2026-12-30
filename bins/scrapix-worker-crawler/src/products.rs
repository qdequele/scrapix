//! Order product-focused crawls before queueing, as well as in the
//! frontier. A small job can dispatch its first links while the remaining
//! links (or sitemap) are still being published.
use scrapix_queue::UrlMessage;
use url::Url;

pub(super) fn product_job(msg: &UrlMessage) -> bool {
    msg.features
        .as_ref()
        .and_then(|f| f.schema.as_ref())
        .is_some_and(|schema| {
            schema.enabled
                && !schema.only_types.is_empty()
                && schema
                    .only_types
                    .iter()
                    .all(|kind| matches!(kind.as_str(), "Product" | "ProductGroup"))
        })
}

/// Leave unfamiliar paths in the queue. A collection is a good way to
/// discover detail pages, and should outrank even a high-priority (100)
/// sitemap entry for a non-product page.
pub(super) fn boost(url: &str) -> i32 {
    let Ok(url) = Url::parse(url) else {
        return 0;
    };
    let path = url.path().trim_end_matches('/').to_ascii_lowercase();
    let mut priority = 0;
    for (i, segment) in path.rsplit('/').enumerate() {
        match segment {
            "products" | "product" | "produits" | "produit" | "p" | "dp" | "item" | "items"
                if i > 0 =>
            {
                return 1000
            }
            "products" | "produits" | "collections" | "collection" | "categories" | "category"
            | "product-category" | "catalog" => priority = 500,
            _ => {}
        }
    }
    priority
}

#[cfg(test)]
mod tests {
    use super::*;
    use scrapix_core::{CrawlUrl, FeaturesConfig, SchemaFeatureConfig};

    #[test]
    fn only_a_product_filter_changes_the_order() {
        let mut msg = UrlMessage::new(CrawlUrl::seed("https://a.test"), "job", "shop");
        assert!(!product_job(&msg));
        for (enabled, types, expected) in [
            (true, vec!["Product", "ProductGroup"], true),
            (true, vec!["Product"], true),
            (false, vec!["Product"], false),
            (true, vec!["Product", "Article"], false),
            (true, vec![], false),
        ] {
            msg.features = Some(FeaturesConfig {
                schema: Some(SchemaFeatureConfig {
                    enabled,
                    only_types: types.into_iter().map(String::from).collect(),
                    convert_dates: false,
                    include_pages: vec![],
                    exclude_pages: vec![],
                }),
                ..Default::default()
            });
            assert_eq!(product_job(&msg), expected);
        }
    }

    #[test]
    fn details_outrank_collections_then_generic_pages() {
        let collection = boost("https://a.test/en-fr/collections/ski-jackets");
        assert!(collection > 100);
        assert_eq!(boost("https://a.test/products/"), collection);
        assert_eq!(boost("https://a.test/en-fr/collections"), collection);
        for path in [
            "en-fr/products/jacket",
            "en-fr/collections/winter/products/jacket",
            "product/tea/",
            "p/SKU",
        ] {
            assert!(boost(&format!("https://a.test/{path}")) > collection + 100);
        }
        for path in [
            "pages/faq",
            "pages/products-are-great",
            "search?q=/products/hat",
        ] {
            assert_eq!(boost(&format!("https://a.test/{path}")), 0);
        }
    }
}
