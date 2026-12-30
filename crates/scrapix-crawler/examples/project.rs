//! Project public HTML fragments using the same options as the scrape API.
//! cargo run -p scrapix-crawler --features browser-cdp --example project -- URL 'table'
#[cfg(not(feature = "browser-cdp"))]
fn main() {
    eprintln!("This example requires --features browser-cdp");
}

#[cfg(feature = "browser-cdp")]
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    use scrapix_crawler::{CdpRendererBuilder, PageOptions};
    use std::time::Duration;

    let mut args = std::env::args().skip(1);
    let url = args
        .next()
        .ok_or_else(|| anyhow::anyhow!("Expected URL and CSS selectors"))?;
    let browser_projection: Vec<_> = args.collect();
    anyhow::ensure!(!browser_projection.is_empty(), "Expected a CSS selector");
    let mut builder = CdpRendererBuilder::new()
        .headless(true)
        .timeout(Duration::from_secs(45));
    if let Ok(chrome) = std::env::var("SCRAPIX_TEST_CHROME") {
        if chrome != "1" {
            builder = builder.executable_path(chrome);
        }
    }
    let browser = builder.build().await?;
    let options = PageOptions {
        browser_projection,
        timeout: Some(Duration::from_secs(60)),
        ..Default::default()
    };
    let page = browser.render_page(&url, &options).await?;
    eprintln!("HTTP {} • {} bytes", page.status, page.html.len());
    anyhow::ensure!((200..300).contains(&page.status), "Request failed");
    println!("{}", page.html);
    Ok(())
}
