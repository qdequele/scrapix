use std::pin::pin;
use std::time::Duration;

use anyhow::{Context, Result};
use colored::Colorize;
use futures::StreamExt;
use tabled::Table;
use tokio::time::{Instant, MissedTickBehavior};

use crate::client::ApiClient;
use crate::error::CodedError;
use crate::output::{create_spinner, print_info, print_json, print_success, print_warning};
use crate::types::{CreateCrawlResponse, JobRow, JobStatusResponse};

use scrapix_core::CrawlConfig;

pub async fn handle_crawl(
    client: &ApiClient,
    config_path: Option<String>,
    inline_json: Option<String>,
    sync: bool,
    follow: bool,
    json: bool,
) -> Result<()> {
    let config = parse_config(config_path, inline_json)?;

    if config.start_urls.is_empty() {
        return Err(
            CodedError::validation("Configuration must include at least one start_url").into(),
        );
    }
    if config.index_uid.is_empty() {
        return Err(CodedError::validation("Configuration must include index_uid").into());
    }

    if !json {
        print_info(&format!(
            "Starting crawl job for {} URLs targeting index '{}'",
            config.start_urls.len(),
            config.index_uid
        ));
    }

    let spinner = if !json {
        Some(create_spinner(if sync {
            "Waiting for crawl to complete..."
        } else {
            "Submitting crawl job..."
        }))
    } else {
        None
    };

    if sync {
        let job: JobStatusResponse = client.post_crawl_sync(&config).await?;
        if let Some(sp) = spinner {
            sp.finish_and_clear();
        }
        if json {
            print_json(&job);
        } else {
            print_job_status_text(&job);
            for warning in &job.warnings {
                print_warning(warning);
            }
        }
        return job_outcome(&job);
    }

    let response: CreateCrawlResponse = client.post("/crawl", &config).await?;

    if let Some(sp) = spinner {
        sp.finish_and_clear();
    }

    if json {
        print_json(&response);
    } else {
        print_success(&format!("Job created: {}", response.job_id.cyan()));
        eprintln!("  {} {}", "Status:".dimmed(), response.status);
        eprintln!("  {} {}", "Index:".dimmed(), response.index_uid);
        eprintln!("  {} {}", "URLs:".dimmed(), response.start_urls_count);
        eprintln!();

        for warning in &response.warnings {
            print_warning(warning);
        }
        if !response.warnings.is_empty() {
            eprintln!();
        }

        if follow {
            print_info("Following job events (Ctrl+C to stop)...");
            eprintln!();
        } else {
            eprintln!(
                "{}",
                format!("Run 'scrapix job {}' to check progress", response.job_id).dimmed()
            );
            eprintln!(
                "{}",
                format!(
                    "Run 'scrapix job {} --events' to stream events",
                    response.job_id
                )
                .dimmed()
            );
        }
    }

    if follow {
        handle_events(client, &response.job_id, json).await?;
    }

    Ok(())
}

pub async fn handle_jobs(
    client: &ApiClient,
    limit: usize,
    offset: usize,
    status_filter: Option<String>,
    json: bool,
) -> Result<()> {
    let mut path = format!("/jobs?limit={}&offset={}", limit, offset);
    if let Some(ref status) = status_filter {
        path.push_str(&format!("&status={}", status));
    }

    let jobs: Vec<JobStatusResponse> = client.get(&path).await?;

    if json {
        print_json(&jobs);
    } else {
        if jobs.is_empty() {
            print_info("No jobs found");
            return Ok(());
        }

        let rows: Vec<JobRow> = jobs.into_iter().map(JobRow::from).collect();
        let table = Table::new(rows).to_string();
        println!("{}", table);
    }

    Ok(())
}

pub async fn handle_job(
    client: &ApiClient,
    job_id: &str,
    watch: bool,
    events: bool,
    json: bool,
) -> Result<()> {
    if events {
        return handle_events(client, job_id, json).await;
    }

    if watch && !json {
        loop {
            print!("\x1B[2J\x1B[1;1H");
            let status: JobStatusResponse = client.get(&format!("/job/{}/status", job_id)).await?;
            print_job_status_text(&status);

            if is_finished(&status) {
                break;
            }

            eprintln!("{}", "Refreshing every 2s... (Ctrl+C to stop)".dimmed());
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    } else {
        let status: JobStatusResponse = client.get(&format!("/job/{}/status", job_id)).await?;

        if json {
            print_json(&status);
        } else {
            print_job_status_text(&status);
        }
    }

    Ok(())
}

pub async fn handle_job_cancel(client: &ApiClient, job_id: &str, json: bool) -> Result<()> {
    let status: JobStatusResponse = client.delete(&format!("/job/{}", job_id)).await?;

    if json {
        print_json(&status);
    } else {
        print_success(&format!("Job {} cancelled", job_id.cyan()));
    }

    Ok(())
}

/// How often the job's status is read while its events are followed: a server
/// can keep the stream open after the job's last event, or drop that event
/// when the reader is slow.
const STATUS_POLL_INTERVAL: Duration = Duration::from_secs(15);
const STATUS_POLL_TIMEOUT: Duration = Duration::from_secs(10);
/// Failed status reads in a row before the server is given up on.
const MAX_STATUS_FAILURES: u32 = 4;
/// Time left to the last events once the status says the job is over.
const LAST_EVENTS_GRACE: Duration = Duration::from_secs(2);

/// Prints a job's events until it ends. An error when the job did not
/// complete, or when the stream ends and the job is not known to be over.
pub async fn handle_events(client: &ApiClient, job_id: &str, json: bool) -> Result<()> {
    let stream = client.stream_events(job_id).await?;
    let mut stream = pin!(stream);
    let mut lines = LineBuffer::default();

    let mut poll = tokio::time::interval(STATUS_POLL_INTERVAL);
    poll.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut failures = 0;
    let mut finished: Option<(JobStatusResponse, Instant)> = None;
    let grace_end = |finished: &Option<(JobStatusResponse, Instant)>| {
        finished.as_ref().map_or_else(Instant::now, |(_, at)| *at)
    };

    loop {
        tokio::select! {
            chunk = stream.next() => {
                let error = match chunk {
                    Some(Ok(chunk)) => {
                        for line in lines.push(&chunk) {
                            if let Some(outcome) = handle_event_line(job_id, &line, json) {
                                return outcome;
                            }
                        }
                        continue;
                    }
                    Some(Err(e)) => format!(" ({:#})", e),
                    None => String::new(),
                };
                if let Ok(job) = read_status(client, job_id).await {
                    if is_finished(&job) {
                        return finish(&job, json);
                    }
                }
                anyhow::bail!(
                    "The event stream ended before the job{}. It may still be running: \
                     check `scrapix job {}`",
                    error,
                    job_id
                );
            }
            _ = poll.tick(), if finished.is_none() => {
                match read_status(client, job_id).await {
                    Ok(job) => {
                        failures = 0;
                        if is_finished(&job) {
                            finished = Some((job, Instant::now() + LAST_EVENTS_GRACE));
                        }
                    }
                    Err(e) => {
                        failures += 1;
                        if failures >= MAX_STATUS_FAILURES {
                            return Err(e).context("Lost the API server while following the job");
                        }
                    }
                }
            }
            _ = tokio::time::sleep_until(grace_end(&finished)), if finished.is_some() => {
                if let Some((job, _)) = &finished {
                    return finish(job, json);
                }
            }
        }
    }
}

async fn read_status(client: &ApiClient, job_id: &str) -> Result<JobStatusResponse> {
    let path = format!("/job/{}/status", job_id);
    tokio::time::timeout(STATUS_POLL_TIMEOUT, client.get(&path))
        .await
        .context("The API server did not answer")?
}

fn finish(job: &JobStatusResponse, json: bool) -> Result<()> {
    if !json {
        print_job_status_text(job);
    }
    job_outcome(job)
}

fn is_finished(job: &JobStatusResponse) -> bool {
    matches!(job.status.as_str(), "completed" | "failed" | "cancelled")
}

fn job_outcome(job: &JobStatusResponse) -> Result<()> {
    if job.status == "completed" {
        return Ok(());
    }
    match &job.error_message {
        Some(error) => anyhow::bail!("Job {} {}: {}", job.job_id, job.status, error),
        None => anyhow::bail!("Job {} {}", job.job_id, job.status),
    }
}

/// Cuts a byte stream into lines, whatever the size of its chunks.
#[derive(Default)]
struct LineBuffer(Vec<u8>);

impl LineBuffer {
    /// The lines `chunk` completes, without their end.
    fn push(&mut self, chunk: &[u8]) -> Vec<String> {
        let searched = self.0.len();
        self.0.extend_from_slice(chunk);
        let Some(end) = chunk.iter().rposition(|byte| *byte == b'\n') else {
            return Vec::new();
        };
        let rest = self.0.split_off(searched + end + 1);
        let complete = std::mem::replace(&mut self.0, rest);
        String::from_utf8_lossy(&complete)
            .lines()
            .map(str::to_string)
            .collect()
    }
}

/// Prints the event of a stream line. The job's outcome when it is the last.
fn handle_event_line(job_id: &str, line: &str, json: bool) -> Option<Result<()>> {
    let data = line.strip_prefix("data:")?.trim();
    if data.is_empty() {
        return None;
    }
    let event = serde_json::from_str::<serde_json::Value>(data).ok();
    match &event {
        Some(event) if !json => print_event(event),
        _ => println!("{}", data),
    }

    let event = event?;
    match event.get("type")?.as_str()? {
        "job_completed" => Some(Ok(())),
        "job_failed" => {
            let error = event.get("error").and_then(|v| v.as_str());
            Some(Err(anyhow::anyhow!(
                "Job {} failed: {}",
                job_id,
                error.unwrap_or("unknown error")
            )))
        }
        _ => None,
    }
}

fn parse_config(config_path: Option<String>, inline_json: Option<String>) -> Result<CrawlConfig> {
    if let Some(path) = config_path {
        let content = std::fs::read_to_string(&path)
            .with_context(|| format!("Failed to read config file: {}", path))?;
        serde_json::from_str(&content).with_context(|| {
            CodedError::validation(format!("Failed to parse config file: {}", path))
        })
    } else if let Some(json) = inline_json {
        serde_json::from_str(&json).context(CodedError::validation("Failed to parse inline config"))
    } else {
        anyhow::bail!("Config file path or --inline JSON required")
    }
}

fn print_job_status_text(job: &JobStatusResponse) {
    let status_color = match job.status.as_str() {
        "running" => "yellow",
        "completed" => "green",
        "failed" | "cancelled" => "red",
        _ => "white",
    };

    eprintln!();
    eprintln!("{}", "Job Status".bold().underline());
    eprintln!();
    eprintln!("  {} {}", "Job ID:".dimmed(), job.job_id);
    eprintln!(
        "  {} {}",
        "Status:".dimmed(),
        job.status.color(status_color).bold()
    );
    eprintln!("  {} {}", "Index:".dimmed(), job.index_uid);
    eprintln!();
    eprintln!("{}", "Progress".bold());
    eprintln!("  {} {}", "Pages Crawled:".dimmed(), job.pages_crawled);
    eprintln!("  {} {}", "Pages Indexed:".dimmed(), job.pages_indexed);
    eprintln!("  {} {}", "Documents Sent:".dimmed(), job.documents_sent);
    eprintln!(
        "  {} {}",
        "Errors:".dimmed(),
        if job.errors > 0 {
            job.errors.to_string().red().to_string()
        } else {
            job.errors.to_string()
        }
    );
    eprintln!("  {} {:.2}/s", "Crawl Rate:".dimmed(), job.crawl_rate);
    if let Some(eta) = job.eta_seconds {
        eprintln!("  {} {}s", "ETA:".dimmed(), eta);
    }

    eprintln!();
    eprintln!("{}", "Timing".bold());
    if let Some(ref started) = job.started_at {
        eprintln!("  {} {}", "Started:".dimmed(), started);
    }
    if let Some(ref completed) = job.completed_at {
        eprintln!("  {} {}", "Completed:".dimmed(), completed);
    }
    if let Some(duration) = job.duration_seconds {
        eprintln!("  {} {}s", "Duration:".dimmed(), duration);
    }
    if let Some(ref error) = job.error_message {
        eprintln!();
        eprintln!("{}", "Error".bold().red());
        eprintln!("  {}", error.red());
    }
    eprintln!();
}

fn print_event(event: &serde_json::Value) {
    let timestamp = chrono::Utc::now().format("%H:%M:%S").to_string();

    if let Some(event_type) = event.get("type").and_then(|v| v.as_str()) {
        let icon = match event_type {
            "page_crawled" => "📄",
            "page_failed" => "❌",
            "urls_discovered" => "🔗",
            "job_started" => "🚀",
            "job_completed" => "✅",
            "job_failed" => "💥",
            _ => "📌",
        };

        let message = match event_type {
            "page_crawled" => {
                let url = event
                    .get("url")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                let status = event.get("status").and_then(|v| v.as_u64()).unwrap_or(0);
                format!("Crawled {} ({})", url.cyan(), status)
            }
            "page_failed" => {
                let url = event
                    .get("url")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                let error = event
                    .get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown error");
                format!("Failed {} - {}", url.red(), error)
            }
            "urls_discovered" => {
                let count = event.get("count").and_then(|v| v.as_u64()).unwrap_or(0);
                let source = event
                    .get("source_url")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                format!(
                    "Discovered {} URLs from {}",
                    count.to_string().green(),
                    source
                )
            }
            "job_started" => {
                let job_id = event
                    .get("job_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                format!("Job {} started", job_id.cyan())
            }
            "job_completed" => {
                let pages = event
                    .get("pages_crawled")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                format!(
                    "Job completed - {} pages crawled",
                    pages.to_string().green()
                )
            }
            "job_failed" => {
                let error = event
                    .get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown error");
                format!("Job failed: {}", error.red())
            }
            _ => format!("{:?}", event),
        };

        eprintln!("{} {} {}", timestamp.dimmed(), icon, message);
    } else {
        eprintln!("{} {:?}", timestamp.dimmed(), event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{Body, Bytes};
    use axum::routing::{get, post};
    use axum::Router;
    use serde_json::json;

    fn status(status: &str) -> serde_json::Value {
        json!({
            "job_id": "j1", "job_type": "crawl", "status": status, "index_uid": "t",
            "pages_crawled": 1, "pages_indexed": 1, "documents_sent": 1, "errors": 0,
            "crawl_rate": 1.0,
        })
    }

    /// An API whose event stream sends `chunks`, then stays open or ends,
    /// and whose job is in `job_status` (`None`: no status route).
    async fn api(
        chunks: &'static [&'static str],
        stays_open: bool,
        job_status: Option<&'static str>,
    ) -> ApiClient {
        let events = move || async move {
            let sent = futures::stream::iter(chunks.iter().copied()).then(|chunk| async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                Ok::<_, std::io::Error>(Bytes::from(chunk))
            });
            let rest = if stays_open {
                futures::stream::pending().left_stream()
            } else {
                futures::stream::empty().right_stream()
            };
            Body::from_stream(sent.chain(rest))
        };
        let mut app = Router::new().route("/job/j1/events", get(events));
        if let Some(job_status) = job_status {
            app = app.route(
                "/job/j1/status",
                get(move || async move { axum::Json(status(job_status)) }),
            );
        }
        serve(app).await
    }

    async fn serve(app: Router) -> ApiClient {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        ApiClient::new(&url, None)
    }

    async fn follow(client: &ApiClient) -> Result<()> {
        tokio::time::timeout(Duration::from_secs(10), handle_events(client, "j1", true))
            .await
            .expect("still following")
    }

    #[tokio::test]
    async fn following_stops_on_the_terminal_event_of_an_open_stream() {
        // The last event comes in two chunks.
        let client = api(
            &[
                "data: {\"type\":\"page_crawled\",\"url\":\"u\"}\n\n: ping\n\n",
                "data: {\"type\":\"job_comp",
                "leted\",\"pages_crawled\":1}\n\n",
            ],
            true,
            Some("running"),
        )
        .await;
        follow(&client).await.unwrap();
    }

    #[tokio::test]
    async fn following_a_failed_job_is_an_error() {
        let client = api(
            &["data: {\"type\":\"job_failed\",\"error\":\"cancelled\"}\n\n"],
            true,
            Some("running"),
        )
        .await;
        let error = follow(&client).await.unwrap_err().to_string();
        assert!(error.contains("cancelled"), "{error}");
    }

    #[test]
    fn lines_are_cut_whatever_the_chunks() {
        let text = "data: \u{e9}t\u{e9}\r\n\ndata: b\n";
        for size in 1..=text.len() {
            let mut buffer = LineBuffer::default();
            let lines: Vec<String> = text
                .as_bytes()
                .chunks(size)
                .flat_map(|chunk| buffer.push(chunk))
                .collect();
            assert_eq!(lines, ["data: \u{e9}t\u{e9}", "", "data: b"], "{size}");
        }
    }

    #[tokio::test]
    async fn a_stream_that_ends_before_the_job_is_an_error() {
        const PAGE: &[&str] = &["data: {\"type\":\"page_crawled\",\"url\":\"u\"}\n\n"];
        for job_status in [Some("running"), None] {
            let client = api(PAGE, false, job_status).await;
            assert!(follow(&client).await.is_err(), "{job_status:?}");
        }
    }

    #[tokio::test]
    async fn following_a_finished_job_returns_its_outcome() {
        for stays_open in [true, false] {
            let client = api(&[], stays_open, Some("completed")).await;
            follow(&client).await.unwrap();
            let client = api(&[], stays_open, Some("failed")).await;
            assert!(follow(&client).await.is_err());
        }
    }

    async fn sync_crawl(answer: &'static str) -> Result<()> {
        let app = Router::new().route(
            "/crawl/sync",
            post(move || async move { axum::Json(status(answer)) }),
        );
        let config = json!({ "start_urls": ["https://example.com"], "index_uid": "t" });
        let client = serve(app).await;
        handle_crawl(&client, None, Some(config.to_string()), true, false, false).await
    }

    async fn crawl_exit_code(app: Router, sync: bool) -> i32 {
        let client = serve(app).await;
        let config = json!({ "start_urls": ["https://example.com"], "index_uid": "t" });
        crate::run(crate::Cli {
            api_url: Some(client.base_url),
            api_key: None,
            json: true,
            command: crate::Commands::Crawl {
                config: None,
                sync,
                follow: !sync,
                inline: Some(config.to_string()),
            },
        })
        .await
    }

    #[tokio::test]
    async fn following_with_json_waits_for_the_outcome() {
        for (event, exit_code) in [
            // Words of the job's error never choose the exit code.
            (
                r#"{"type":"job_failed","error":"invalid author: unauthorized"}"#,
                1,
            ),
            (r#"{"type":"job_completed","pages_crawled":1}"#, 0),
        ] {
            let app = Router::new()
                .route(
                    "/crawl",
                    post(|| async {
                        axum::Json(json!({
                            "job_id": "j1", "status": "pending", "index_uid": "t",
                            "start_urls_count": 1, "message": "created",
                        }))
                    }),
                )
                .route(
                    "/job/j1/events",
                    get(move || async move { format!("data: {event}\n\n") }),
                );
            assert_eq!(crawl_exit_code(app, false).await, exit_code, "{event}");
        }
    }

    #[tokio::test]
    async fn the_exit_code_comes_from_the_kind_of_api_error() {
        use axum::http::StatusCode;
        for (status, code, exit_code) in [
            (StatusCode::UNPROCESSABLE_ENTITY, "job_failed", 1),
            (StatusCode::PAYMENT_REQUIRED, "insufficient_credits", 1),
            (StatusCode::UNAUTHORIZED, "unauthorized", 2),
            (StatusCode::BAD_REQUEST, "validation_error", 3),
        ] {
            let error = json!({ "code": code, "error": "The author index is invalid" });
            let app = Router::new().route(
                "/crawl/sync",
                post(move || async move { (status, axum::Json(error)) }),
            );
            assert_eq!(crawl_exit_code(app, true).await, exit_code, "{code}");
        }
    }

    #[tokio::test]
    async fn a_sync_crawl_reads_the_final_job_status() {
        sync_crawl("completed").await.unwrap();
        assert!(sync_crawl("failed").await.is_err());
    }
}
