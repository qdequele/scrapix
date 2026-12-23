//! The CLI's request and response types against the public API contract:
//! the API ignores fields it does not know, so a wrong name fails silently.

use serde_json::{json, Map, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::client::ApiClient;
use crate::commands::{map::handle_map, scrape::handle_scrape, search::handle_search};
use crate::types::*;

fn spec() -> Value {
    serde_json::from_str(include_str!("../../../contracts/openapi.json")).unwrap()
}

fn resolve<'a>(spec: &'a Value, schema: &'a Value) -> &'a Value {
    match schema.get("$ref").and_then(Value::as_str) {
        Some(reference) => resolve(spec, spec.pointer(&reference[1..]).unwrap()),
        None => schema,
    }
}

fn types(schema: &Value) -> Vec<&str> {
    match &schema["type"] {
        Value::String(one) => vec![one],
        Value::Array(many) => many.iter().filter_map(Value::as_str).collect(),
        _ => vec![],
    }
}

/// Every key of `value` exists in the schema, with a value it allows.
fn check(spec: &Value, schema: &Value, value: &Value, at: &str) -> Result<(), String> {
    let schema = resolve(spec, schema);
    if let Some(variants) = schema["oneOf"].as_array() {
        let errors: Vec<String> = variants
            .iter()
            .filter_map(|v| check(spec, v, value, at).err())
            .collect();
        return if errors.len() < variants.len() {
            Ok(())
        } else {
            Err(errors.join("; "))
        };
    }
    if let Some(allowed) = schema["enum"].as_array() {
        return if allowed.contains(value) {
            Ok(())
        } else {
            Err(format!("{at}: {value} is not one of {allowed:?}"))
        };
    }

    let allowed = types(schema);
    let actual = match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    };
    let matches =
        |t: &&str| *t == actual || (*t == "integer" && (value.is_u64() || value.is_i64()));
    if !allowed.is_empty() && !allowed.iter().any(matches) {
        return Err(format!("{at}: {actual} where {allowed:?} is expected"));
    }

    if let Some(items) = value.as_array() {
        for item in items {
            check(spec, &schema["items"], item, &format!("{at}[]"))?;
        }
    }
    if let (Some(object), "object") = (value.as_object(), actual) {
        for (key, inner) in object {
            let field = schema["properties"]
                .get(key)
                .or_else(|| schema.get("additionalProperties"))
                .or_else(|| allowed.is_empty().then_some(&Value::Null))
                .ok_or_else(|| format!("{at}.{key}: unknown field"))?;
            check(spec, field, inner, &format!("{at}.{key}"))?;
        }
        for required in schema["required"].as_array().into_iter().flatten() {
            let required = required.as_str().unwrap();
            if !object.contains_key(required) {
                return Err(format!("{at}.{required}: missing"));
            }
        }
    }
    Ok(())
}

/// The smallest value the schema allows: required fields only.
fn sample(spec: &Value, schema: &Value) -> Value {
    let schema = resolve(spec, schema);
    if let Some(parts) = schema["allOf"].as_array() {
        let mut merged = Map::new();
        for part in parts {
            if let Value::Object(fields) = sample(spec, part) {
                merged.extend(fields);
            }
        }
        return Value::Object(merged);
    }
    if let Some(variants) = schema["oneOf"].as_array() {
        return sample(spec, &variants[0]);
    }
    if let Some(allowed) = schema["enum"].as_array() {
        return allowed[0].clone();
    }
    match types(schema).first() {
        Some(&"string") => json!("text"),
        Some(&"integer") => json!(1),
        Some(&"number") => json!(1.5),
        Some(&"boolean") => json!(true),
        Some(&"null") => Value::Null,
        Some(&"array") => match schema["prefixItems"].as_array() {
            Some(items) => items.iter().map(|item| sample(spec, item)).collect(),
            None => Value::Array(
                schema
                    .get("items")
                    .map(|item| sample(spec, item))
                    .into_iter()
                    .collect(),
            ),
        },
        _ => {
            let required = schema["required"].as_array().into_iter().flatten();
            Value::Object(
                required
                    .filter_map(Value::as_str)
                    .map(|key| (key.to_string(), sample(spec, &schema["properties"][key])))
                    .collect(),
            )
        }
    }
}

fn component(name: &str) -> Value {
    json!({ "$ref": format!("#/components/schemas/{name}") })
}

#[test]
fn responses_of_the_contract_parse() {
    let spec = spec();
    let mut failures = Vec::new();
    macro_rules! parses {
        ($($schema:literal => $type:ty),+ $(,)?) => {$(
            if let Err(e) = serde_json::from_value::<$type>(sample(&spec, &component($schema))) {
                failures.push(format!("{} as {}: {e}", $schema, stringify!($type)));
            }
        )+};
    }
    parses! {
        "ApiError" => ApiError,
        "HealthResponse" => HealthResponse,
        "ScrapeResponse" => ScrapeResponse,
        "MapResponse" => MapResponse,
        "CreateCrawlResponse" => CreateCrawlResponse,
        "CrawlSyncResponse" => JobStatusResponse,
        "JobStatusResponse" => JobStatusResponse,
        "SystemStatsResponse" => SystemStatsResponse,
        "ErrorsResponse" => ErrorsResponse,
        "DomainsResponse" => DomainsResponse,
        "CrawlConfigRecord" => CrawlConfigRecord,
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// `/search` answers with Meilisearch's own body.
#[test]
fn search_totals_are_read() {
    let response: SearchResponse = serde_json::from_value(json!({
        "hits": [], "query": "q", "processingTimeMs": 1, "estimatedTotalHits": 3,
    }))
    .unwrap();
    assert_eq!(response.processing_time_ms, Some(1));
    assert_eq!(response.estimated_total_hits, Some(3));
    // The `--json` output keeps its names.
    let printed = serde_json::to_value(&response).unwrap();
    assert_eq!(printed["estimated_total_hits"], 3);
}

/// A server answering `endpoint` with the contract's smallest response.
async fn server(endpoint: &str, body: Value) -> (MockServer, ApiClient) {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(endpoint))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(&server)
        .await;
    let client = ApiClient::new(&server.uri(), None);
    (server, client)
}

async fn sent(server: &MockServer) -> Value {
    let requests = server.received_requests().await.unwrap();
    requests.last().unwrap().body_json().unwrap()
}

#[tokio::test]
async fn every_scrape_flag_reaches_the_api() {
    let spec = spec();
    let (server, client) = server("/scrape", sample(&spec, &component("ScrapeResponse"))).await;
    handle_scrape(
        &client,
        "https://example.com".into(),
        Some("html".into()),
        true,
        true,
        Some(5_000),
        vec!["price=.price".into(), "meta[name=author]".into()],
        true,
        Some("the price".into()),
        false,
    )
    .await
    .unwrap();

    let body = sent(&server).await;
    check(&spec, &component("ScrapeRequest"), &body, "scrape").unwrap();
    assert_eq!(
        body,
        json!({
            "url": "https://example.com",
            "formats": ["html"],
            "only_main_content": true,
            "render_js": true,
            "timeout_ms": 5000,
            "extract": { "price": ".price", "meta[name=author]": "meta[name=author]" },
            "ai": { "summary": true, "extract": { "prompt": "the price" } },
        })
    );
}

#[tokio::test]
async fn every_scrape_format_is_one_the_api_knows() {
    let spec = spec();
    let (server, client) = server("/scrape", sample(&spec, &component("ScrapeResponse"))).await;
    let scrape = |format: Option<&str>| {
        handle_scrape(
            &client,
            "https://example.com".into(),
            format.map(str::to_string),
            false,
            false,
            None,
            vec![],
            false,
            None,
            false,
        )
    };
    for (format, expected) in [
        (None, "markdown"),
        (Some("md"), "markdown"),
        (Some("html"), "html"),
        (Some("text"), "content"),
        (Some("raw"), "rawhtml"),
        (Some("links"), "links"),
        (Some("metadata"), "metadata"),
    ] {
        scrape(format).await.unwrap();
        let body = sent(&server).await;
        check(&spec, &component("ScrapeRequest"), &body, "scrape").unwrap();
        assert_eq!(
            body,
            json!({ "url": "https://example.com", "formats": [expected] })
        );
    }
    assert!(scrape(Some("docx")).await.is_err());
}

#[tokio::test]
async fn every_map_flag_reaches_the_api() {
    let spec = spec();
    let (server, client) = server("/map", sample(&spec, &component("MapResponse"))).await;
    handle_map(
        &client,
        "https://example.com".into(),
        Some(10),
        Some(2),
        Some("docs".into()),
        true,
        true,
        false,
    )
    .await
    .unwrap();

    let body = sent(&server).await;
    check(&spec, &component("MapRequest"), &body, "map").unwrap();
    assert_eq!(
        body,
        json!({
            "url": "https://example.com",
            "limit": 10,
            "depth": 2,
            "search": "docs",
            "sitemap": false,
            "get_title": false,
            "get_description": false,
        })
    );
}

#[tokio::test]
async fn every_search_flag_reaches_the_api() {
    let spec = spec();
    let (server, client) = server("/search", json!({ "hits": [], "query": "q" })).await;
    handle_search(
        &client,
        "https://example.com".into(),
        "q".into(),
        Some(5),
        Some(5),
        Some("depth = 1".into()),
        vec!["depth:asc".into()],
        false,
    )
    .await
    .unwrap();
    check(
        &spec,
        &component("SearchRequest"),
        &sent(&server).await,
        "search",
    )
    .unwrap();
}
