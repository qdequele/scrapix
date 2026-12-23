use std::collections::BTreeMap;

use anyhow::{Context, Result};
use colored::Colorize;

use crate::client::ApiClient;
use crate::output::{create_spinner, print_json, print_warning};
use crate::types::{ScrapeAiExtract, ScrapeAiOptions, ScrapeRequest, ScrapeResponse};

#[allow(clippy::too_many_arguments)]
pub async fn handle_scrape(
    client: &ApiClient,
    url: String,
    format: Option<String>,
    main_content: bool,
    js: bool,
    timeout: Option<u64>,
    extract: Vec<String>,
    ai_summary: bool,
    ai_extract: Option<String>,
    json: bool,
) -> Result<()> {
    let format = api_format(format.as_deref().unwrap_or("markdown"))?;

    let ai = (ai_summary || ai_extract.is_some()).then(|| ScrapeAiOptions {
        summary: ai_summary.then_some(true),
        extract: ai_extract.map(|prompt| ScrapeAiExtract { prompt }),
    });

    let request = ScrapeRequest {
        url: url.clone(),
        formats: vec![format],
        only_main_content: main_content.then_some(true),
        render_js: js.then_some(true),
        timeout_ms: timeout,
        extract: parse_extract(&extract)?,
        ai,
    };

    let spinner = if !json {
        Some(create_spinner(&format!("Scraping {}", url)))
    } else {
        None
    };

    let response: serde_json::Value = client.post("/scrape", &request).await?;

    if let Some(sp) = spinner {
        sp.finish_and_clear();
    }

    if json {
        print_json(&response);
    } else {
        let response: ScrapeResponse =
            serde_json::from_value(response).context("Failed to parse response")?;

        // Output the content to stdout for piping
        let content = match format {
            "html" => response.html,
            "rawhtml" => response.raw_html,
            "content" => response.content,
            "links" => response.links.map(|links| links.join("\n")),
            "metadata" => response
                .metadata
                .map(|metadata| serde_json::to_string_pretty(&metadata))
                .transpose()?,
            _ => response.markdown,
        };
        match content {
            Some(content) => println!("{}", content),
            None => print_warning(&format!("The response has no {}", format)),
        }
        if let Some(ref warning) = response.warning {
            print_warning(warning);
        }

        // Show extracted fields and AI results on stderr
        if let Some(ref fields) = response.extract {
            print_section("Extracted Fields", &serde_json::to_string_pretty(fields)?);
        }
        if let Some(ref ai) = response.ai {
            if let Some(ref summary) = ai.summary {
                print_section("AI Summary", summary);
            }
            if let Some(ref extraction) = ai.extract {
                print_section("AI Extraction", &serde_json::to_string_pretty(extraction)?);
            }
        }
    }

    Ok(())
}

fn print_section(title: &str, body: &str) {
    eprintln!();
    eprintln!("{}", title.bold().underline());
    eprintln!("{}", body);
}

/// The API's name for a `--format` value.
fn api_format(format: &str) -> Result<&'static str> {
    Ok(match format {
        "md" | "markdown" => "markdown",
        "html" => "html",
        "raw" | "rawhtml" | "raw_html" => "rawhtml",
        "text" | "content" => "content",
        "links" => "links",
        "metadata" => "metadata",
        _ => anyhow::bail!(
            "Unknown format '{}' (expected md, html, text, raw, links or metadata)",
            format
        ),
    })
}

/// `--extract name=selector`, or `--extract selector`, which names the field
/// after the selector. A selector can hold a `=` of its own (`a[rel=next]`),
/// so only a plain word before it is a name.
fn parse_extract(flags: &[String]) -> Result<BTreeMap<String, String>> {
    let mut fields = BTreeMap::new();
    for flag in flags {
        let is_name = |name: &str| {
            !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_alphanumeric() || c == '_' || c == '-')
        };
        let (name, selector) = match flag.split_once('=') {
            Some((name, selector)) if is_name(name) => (name, selector),
            _ => (flag.as_str(), flag.as_str()),
        };
        if fields
            .insert(name.to_string(), selector.to_string())
            .is_some()
        {
            anyhow::bail!("--extract names the field '{}' twice", name);
        }
    }
    Ok(fields)
}
