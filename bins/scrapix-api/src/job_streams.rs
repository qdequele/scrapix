//! Live job events, over SSE (`GET /job/{id}/events`) and WebSocket (`/ws`,
//! `/ws/job/{id}`).
//!
//! All followers share one broadcast channel, so a slow one can miss events,
//! the last one of its job included. What tells a follower that a job is over
//! is therefore the job's state: it is read after subscribing and again after
//! every lag. Every terminal transition sets the state before it broadcasts,
//! so no end can fall in between. A stream also ends on shutdown.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use axum::{
    extract::{
        ws::{close_code, CloseFrame, Message, WebSocket, WebSocketUpgrade},
        Extension, Path, State,
    },
    http::{HeaderMap, StatusCode},
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
};
use scrapix_core::{JobState, JobStatus};
use scrapix_queue::CrawlEvent;
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, watch};
use tracing::{debug, info, warn};

use crate::auth::AuthenticatedAccount;
use crate::{
    check_job_ownership, extract_account_context, AccountContext, ApiError, AppState,
    JobStatusResponse,
};

/// SSE id of a job's last event. A browser's `EventSource` reconnects when a
/// stream ends and sends it back: the answer is then a 204, which stops it.
const TERMINAL_EVENT_ID: &str = "end";

/// Time a WebSocket client gets to take the close frame.
const WS_CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

/// The event that says how `job` ended, `None` while it is not over. A
/// cancelled job is a failed one whose error is `cancelled`.
pub(crate) fn terminal_event(job: &JobState) -> Option<CrawlEvent> {
    let failed = |error: String| CrawlEvent::JobFailed {
        job_id: job.job_id.clone(),
        account_id: job.project_id.clone(),
        error,
        timestamp: ended_at(job),
    };
    match job.status {
        JobStatus::Completed => Some(CrawlEvent::JobCompleted {
            job_id: job.job_id.clone(),
            account_id: job.project_id.clone(),
            pages_crawled: job.pages_crawled,
            documents_indexed: job.pages_indexed,
            errors: job.errors,
            bytes_downloaded: job.bytes_downloaded,
            duration_secs: job.duration_seconds().unwrap_or(0).max(0) as u64,
            timestamp: ended_at(job),
        }),
        JobStatus::Failed => Some(failed(
            job.error_message
                .clone()
                .unwrap_or_else(|| "Job failed".to_string()),
        )),
        JobStatus::Cancelled => Some(failed("cancelled".to_string())),
        _ => None,
    }
}

fn ended_at(job: &JobState) -> i64 {
    job.completed_at
        .unwrap_or_else(chrono::Utc::now)
        .timestamp_millis()
}

fn is_end(event: &CrawlEvent) -> bool {
    matches!(
        event,
        CrawlEvent::JobCompleted { .. } | CrawlEvent::JobFailed { .. }
    )
}

/// Resolves once the engine shuts down (at once if it already is).
pub(crate) async fn shutting_down(shutdown: &mut watch::Receiver<bool>) {
    let _ = shutdown.wait_for(|stop| *stop).await;
}

// ============================================================================
// SSE
// ============================================================================

#[derive(Debug)]
enum Followed {
    Event(CrawlEvent),
    /// Nothing follows. Without an event on shutdown, or when the job was
    /// deleted.
    Ended(Option<CrawlEvent>),
}

/// The events of one job, until it is over.
struct JobFollower {
    state: Arc<AppState>,
    job_id: String,
    events: broadcast::Receiver<(String, CrawlEvent)>,
    shutdown: watch::Receiver<bool>,
    /// The job's state must be read before waiting for an event.
    check_state: bool,
}

impl JobFollower {
    fn new(state: Arc<AppState>, job_id: &str) -> Self {
        Self {
            events: state.crawl.event_tx.subscribe(),
            shutdown: state.shutdown.subscribe(),
            job_id: job_id.to_string(),
            check_state: true,
            state,
        }
    }

    async fn next(&mut self) -> Followed {
        loop {
            if std::mem::take(&mut self.check_state) {
                match self.state.get_job(&self.job_id) {
                    None => return Followed::Ended(None),
                    Some(job) => {
                        if let Some(end) = terminal_event(&job) {
                            return Followed::Ended(Some(end));
                        }
                    }
                }
            }
            let received = tokio::select! {
                _ = shutting_down(&mut self.shutdown) => return Followed::Ended(None),
                received = self.events.recv() => received,
            };
            match received {
                Ok((job_id, event)) if job_id == self.job_id => {
                    return if is_end(&event) {
                        Followed::Ended(Some(event))
                    } else {
                        Followed::Event(event)
                    };
                }
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    warn!(job_id = %self.job_id, "SSE client lagged, skipped {} events", n);
                    self.check_state = true;
                }
                Err(broadcast::error::RecvError::Closed) => return Followed::Ended(None),
            }
        }
    }
}

/// SSE stream of a job's events. It ends after the job's last event
/// (`job_completed` or `job_failed`), sent at once if the job is over.
pub(crate) async fn job_events(
    State(state): State<Arc<AppState>>,
    account_ext: Option<Extension<AuthenticatedAccount>>,
    Path(job_id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let account_ctx = extract_account_context(&account_ext).await;
    let job = state
        .get_job(&job_id)
        .ok_or_else(|| ApiError::new("Job not found", "not_found"))?;
    check_job_ownership(&job, &account_ctx)?;

    if headers
        .get("last-event-id")
        .is_some_and(|id| id == TERMINAL_EVENT_ID)
    {
        return Ok(StatusCode::NO_CONTENT.into_response());
    }

    let follower = JobFollower::new(state, &job_id);
    let stream = futures::stream::unfold(Some(follower), |follower| async move {
        let mut follower = follower?;
        let (event, sse, rest) = match follower.next().await {
            Followed::Event(event) => (event, Event::default(), Some(follower)),
            Followed::Ended(Some(event)) => (event, Event::default().id(TERMINAL_EVENT_ID), None),
            Followed::Ended(None) => return None,
        };
        let data = serde_json::to_string(&event).ok()?;
        Some((Ok::<_, std::convert::Infallible>(sse.data(data)), rest))
    });
    Ok(Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response())
}

// ============================================================================
// WebSocket
// ============================================================================

/// WebSocket message from client
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum WsClientMessage {
    /// Subscribe to job events
    Subscribe { job_id: String },
    /// Unsubscribe from job events
    Unsubscribe { job_id: String },
    /// Request current job status
    GetStatus { job_id: String },
    /// Ping for keepalive
    Ping,
}

/// WebSocket message to client
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum WsServerMessage {
    /// Job event notification
    Event { job_id: String, event: CrawlEvent },
    /// Job status response
    Status {
        job_id: String,
        status: Box<JobStatusResponse>,
    },
    /// Subscription confirmed
    Subscribed { job_id: String },
    /// Unsubscription confirmed
    Unsubscribed { job_id: String },
    /// Error message
    Error { message: String, code: String },
    /// Pong response
    Pong { timestamp: i64 },
}

impl WsServerMessage {
    fn error(message: &str, code: &str) -> Self {
        Self::Error {
            message: message.to_string(),
            code: code.to_string(),
        }
    }
}

/// WebSocket upgrade handler for real-time events
pub(crate) async fn ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
    account_ext: Option<Extension<AuthenticatedAccount>>,
) -> impl IntoResponse {
    let account_ctx = extract_account_context(&account_ext).await;
    ws.on_upgrade(move |socket| WsSession::new(state, account_ctx, None).run(socket))
}

/// WebSocket handler for a specific job
pub(crate) async fn ws_job_handler(
    ws: WebSocketUpgrade,
    Path(job_id): Path<String>,
    State(state): State<Arc<AppState>>,
    account_ext: Option<Extension<AuthenticatedAccount>>,
) -> Result<impl IntoResponse, ApiError> {
    let account_ctx = extract_account_context(&account_ext).await;
    let job = state
        .get_job(&job_id)
        .ok_or_else(|| ApiError::new("Job not found", "not_found"))?;
    check_job_ownership(&job, &account_ctx)?;
    Ok(ws.on_upgrade(move |socket| WsSession::new(state, account_ctx, Some(job_id)).run(socket)))
}

/// One WebSocket connection. A single task reads and writes: it takes no
/// message or event before its answers to the last one were sent, so a client
/// that does not read holds nothing but its place in the broadcast channel.
pub(crate) struct WsSession {
    state: Arc<AppState>,
    account_ctx: Option<AccountContext>,
    /// The job of a `/ws/job/{id}` connection, which closes when it is over.
    only: Option<String>,
    /// Jobs whose events are sent. A job leaves it with its last event.
    pub(crate) subscriptions: HashSet<String>,
}

impl WsSession {
    pub(crate) fn new(
        state: Arc<AppState>,
        account_ctx: Option<AccountContext>,
        only: Option<String>,
    ) -> Self {
        Self {
            state,
            account_ctx,
            subscriptions: only.iter().cloned().collect(),
            only,
        }
    }

    async fn run(mut self, mut socket: WebSocket) {
        let mut events = self.state.crawl.event_tx.subscribe();
        let mut shutdown = self.state.shutdown.subscribe();
        // `/ws/job/{id}` starts with the job's status.
        let mut answers = self.catch_up_all();
        loop {
            for answer in answers.drain(..) {
                let Ok(json) = serde_json::to_string(&answer) else {
                    continue;
                };
                let sent = tokio::select! {
                    _ = shutting_down(&mut shutdown) => break,
                    sent = socket.send(Message::Text(json.into())) => sent,
                };
                if sent.is_err() {
                    return;
                }
            }
            if self.only.is_some() && self.subscriptions.is_empty() {
                return close(socket, close_code::NORMAL, "job over").await;
            }
            answers = tokio::select! {
                _ = shutting_down(&mut shutdown) => {
                    return close(socket, close_code::AWAY, "shutting down").await;
                }
                message = socket.recv() => match message {
                    Some(Ok(Message::Text(text))) => match serde_json::from_str(&text) {
                        Ok(message) => self.answer(message),
                        Err(e) => {
                            debug!("Invalid WebSocket message: {}", e);
                            vec![WsServerMessage::error("Invalid message", "bad_request")]
                        }
                    },
                    // Pings are answered by axum.
                    Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Binary(_))) => continue,
                    Some(Ok(Message::Close(_))) | None => return,
                    Some(Err(e)) => {
                        debug!("WebSocket error: {}", e);
                        return;
                    }
                },
                event = events.recv() => match event {
                    Ok((job_id, event)) => self.event(job_id, event),
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        warn!("WebSocket client lagged, skipped {} events", n);
                        self.catch_up_all()
                    }
                    Err(broadcast::error::RecvError::Closed) => return,
                },
            };
        }
    }

    fn event(&mut self, job_id: String, event: CrawlEvent) -> Vec<WsServerMessage> {
        let followed = if is_end(&event) {
            self.subscriptions.remove(&job_id)
        } else {
            self.subscriptions.contains(&job_id)
        };
        if followed {
            vec![WsServerMessage::Event { job_id, event }]
        } else {
            Vec::new()
        }
    }

    /// The last event of `job` if it is over: its subscription ends.
    fn end_of(&mut self, job: &JobState) -> Option<WsServerMessage> {
        let event = terminal_event(job)?;
        self.subscriptions.remove(&job.job_id);
        Some(WsServerMessage::Event {
            job_id: job.job_id.clone(),
            event,
        })
    }

    /// Where every followed job stands, for a client that missed events.
    fn catch_up_all(&mut self) -> Vec<WsServerMessage> {
        let mut answers = Vec::new();
        for job_id in self.subscriptions.iter().cloned().collect::<Vec<_>>() {
            let Some(job) = self.state.get_job(&job_id) else {
                self.subscriptions.remove(&job_id);
                answers.push(WsServerMessage::Unsubscribed { job_id });
                continue;
            };
            let end = self.end_of(&job);
            answers.push(WsServerMessage::Status {
                job_id,
                status: Box::new(job.into()),
            });
            answers.extend(end);
        }
        answers
    }

    /// Answer a client message. A job the caller does not own is "not found".
    pub(crate) fn answer(&mut self, message: WsClientMessage) -> Vec<WsServerMessage> {
        let owned = |job_id: &str| {
            self.state
                .get_job(job_id)
                .filter(|job| check_job_ownership(job, &self.account_ctx).is_ok())
        };
        let not_found = || vec![WsServerMessage::error("Job not found", "not_found")];
        match message {
            WsClientMessage::Subscribe { .. } | WsClientMessage::Unsubscribe { .. }
                if self.only.is_some() =>
            {
                vec![WsServerMessage::error(
                    "This connection follows one job: use /ws to choose jobs",
                    "bad_request",
                )]
            }
            WsClientMessage::Subscribe { job_id } => {
                let Some(job) = owned(&job_id) else {
                    return not_found();
                };
                info!(job_id = %job_id, "WebSocket client subscribed to job");
                self.subscriptions.insert(job_id.clone());
                let mut answers = vec![WsServerMessage::Subscribed { job_id }];
                answers.extend(self.end_of(&job));
                answers
            }
            WsClientMessage::Unsubscribe { job_id } => {
                info!(job_id = %job_id, "WebSocket client unsubscribed from job");
                self.subscriptions.remove(&job_id);
                vec![WsServerMessage::Unsubscribed { job_id }]
            }
            WsClientMessage::GetStatus { job_id } => match owned(&job_id) {
                Some(job) => vec![WsServerMessage::Status {
                    job_id,
                    status: Box::new(job.into()),
                }],
                None => not_found(),
            },
            WsClientMessage::Ping => vec![WsServerMessage::Pong {
                timestamp: chrono::Utc::now().timestamp_millis(),
            }],
        }
    }
}

/// Close the connection, and read until the client did too: dropping a socket
/// with unread input could lose the last messages sent.
async fn close(mut socket: WebSocket, code: u16, reason: &'static str) {
    let frame = CloseFrame {
        code,
        reason: reason.into(),
    };
    let _ = tokio::time::timeout(WS_CLOSE_TIMEOUT, async {
        if socket.send(Message::Close(Some(frame))).await.is_ok() {
            while let Some(Ok(_)) = socket.recv().await {}
        }
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::results::test_support::{test_state, test_state_with_lab};
    use futures::{SinkExt, StreamExt};
    use scrapix_queue::ChannelBus;
    use serde_json::{json, Value};
    use tokio_tungstenite::tungstenite;

    type Ws = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    const SOON: Duration = Duration::from_secs(5);

    fn job(state: &AppState, job_id: &str) {
        let mut job = JobState::new(job_id, "idx");
        job.start();
        state.insert_job(job);
    }

    fn page(job_id: &str, n: usize) -> CrawlEvent {
        CrawlEvent::UrlsDiscovered {
            job_id: job_id.into(),
            source_url: "https://a.test".into(),
            count: n,
            timestamp: 0,
        }
    }

    fn failed(job_id: &str, error: &str) -> CrawlEvent {
        CrawlEvent::JobFailed {
            job_id: job_id.into(),
            account_id: None,
            error: error.into(),
            timestamp: 0,
        }
    }

    /// End a job as the engine does: the state first, then the broadcast.
    fn fail(state: &AppState, job_id: &str, error: &str) {
        let event = failed(job_id, error);
        assert!(state.process_event(job_id, &event).applied);
        state.broadcast_event(job_id, event);
    }

    /// Serve `state` on a random port as `run_with_bus` does.
    async fn serve(
        state: &Arc<AppState>,
    ) -> (String, tokio::task::JoinHandle<std::io::Result<()>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let app = crate::router::build_router(state.clone(), &crate::auth::AuthMode::Disabled);
        let state = state.clone();
        let server = tokio::spawn(async move {
            let mut stop = state.shutdown.subscribe();
            let stop = async move { shutting_down(&mut stop).await };
            crate::serve_until(listener, app, &state, stop, 10 * SOON).await
        });
        (addr, server)
    }

    /// The `data:` events of an SSE response, read until the server ends it.
    async fn read_to_end(mut res: reqwest::Response) -> Vec<Value> {
        let mut text = String::new();
        tokio::time::timeout(SOON, async {
            while let Some(chunk) = res.chunk().await.unwrap() {
                text.push_str(&String::from_utf8_lossy(&chunk));
            }
        })
        .await
        .unwrap_or_else(|_| panic!("the stream stayed open after: {text}"));
        text.lines()
            .filter_map(|l| l.strip_prefix("data:"))
            .map(|d| serde_json::from_str(d.trim()).unwrap())
            .collect()
    }

    async fn sse(addr: &str, job_id: &str) -> reqwest::Response {
        reqwest::get(format!("http://{addr}/job/{job_id}/events"))
            .await
            .unwrap()
    }

    async fn ws(addr: &str, path: &str) -> Ws {
        tokio_tungstenite::connect_async(format!("ws://{addr}{path}"))
            .await
            .unwrap()
            .0
    }

    async fn say(ws: &mut Ws, msg: Value) {
        ws.send(tungstenite::Message::text(msg.to_string()))
            .await
            .unwrap();
    }

    /// The next JSON message, `None` once the server closed.
    async fn hear(ws: &mut Ws) -> Option<Value> {
        let msg = tokio::time::timeout(SOON, ws.next())
            .await
            .expect("no message in time")?;
        match msg.unwrap() {
            tungstenite::Message::Text(t) => Some(serde_json::from_str(&t).unwrap()),
            tungstenite::Message::Close(_) => None,
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn sse_ends_with_the_cancel_of_its_job() {
        let state = test_state(&ChannelBus::new());
        job(&state, "j");
        let (addr, _server) = serve(&state).await;
        let res = sse(&addr, "j").await;
        state.cancel("j").unwrap();
        let events = read_to_end(res).await;
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0]["type"], "job_failed");
        assert_eq!(events[0]["error"], "cancelled");
    }

    #[tokio::test]
    async fn sse_of_a_finished_job_sends_its_end_once() {
        let state = test_state(&ChannelBus::new());
        job(&state, "j");
        fail(&state, "j", "boom");
        let (addr, _server) = serve(&state).await;
        let events = read_to_end(sse(&addr, "j").await).await;
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0]["error"], "boom");

        // A browser reconnects when a stream ends: 204 tells it to stop.
        let again = reqwest::Client::new()
            .get(format!("http://{addr}/job/j/events"))
            .header("Last-Event-ID", TERMINAL_EVENT_ID)
            .send()
            .await
            .unwrap();
        assert_eq!(again.status(), 204);
    }

    #[tokio::test]
    async fn a_follower_that_lagged_past_the_end_still_gets_it() {
        let state = test_state(&ChannelBus::new());
        job(&state, "j");
        job(&state, "other");
        let mut follower = JobFollower::new(state.clone(), "j");
        state.broadcast_event("j", page("j", 1));
        assert!(matches!(follower.next().await, Followed::Event(_)));
        fail(&state, "j", "boom");
        for n in 0..10_001 {
            state.broadcast_event("other", page("other", n));
        }
        match tokio::time::timeout(SOON, follower.next()).await.unwrap() {
            Followed::Ended(Some(CrawlEvent::JobFailed { error, .. })) => assert_eq!(error, "boom"),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn a_cancel_is_billed_and_recorded_once_with_followers() {
        let (state, _outbox) = test_state_with_lab(&ChannelBus::new());
        let mut j =
            JobState::with_project("j", "idx", crate::results::test_support::HOSTED_ACCOUNT);
        j.start();
        j.pages_crawled = 3;
        state.insert_job(j);
        let mut follower = JobFollower::new(state.clone(), "j");
        state.cancel("j").unwrap();
        assert!(matches!(follower.next().await, Followed::Ended(Some(_))));
        // What the events consumer would do with it: nothing more.
        assert!(!state.process_event("j", &failed("j", "cancelled")).applied);
        let bills = &state.diagnostics.job_bills_requested;
        assert_eq!(bills.load(std::sync::atomic::Ordering::SeqCst), 1);
        let owed: Vec<String> = state.crawl.pending_lab_events.lock()["j"]
            .iter()
            .map(|e| e.kind.to_string())
            .collect();
        assert_eq!(owed, ["usage.recorded", "job.cancelled"]);
    }

    /// A request that never ends does not keep the server from stopping.
    #[tokio::test]
    async fn a_stuck_request_is_left_behind_at_the_drain_limit() {
        let state = test_state(&ChannelBus::new());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let entered = Arc::new(tokio::sync::Notify::new());
        let (stop, enter) = (entered.clone(), entered);
        let app = axum::Router::new().route(
            "/",
            axum::routing::get(move || async move {
                enter.notify_one();
                std::future::pending::<()>().await
            }),
        );
        let request = tokio::spawn(reqwest::get(url));
        let stop = async move { stop.notified().await };
        let drain = Duration::from_millis(100);
        let served = crate::serve_until(listener, app, &state, stop, drain);
        tokio::time::timeout(SOON, served).await.unwrap().unwrap();
        assert!(*state.shutdown.borrow());
        request.abort();
    }

    #[tokio::test]
    async fn open_streams_do_not_hold_up_the_shutdown() {
        let state = test_state(&ChannelBus::new());
        job(&state, "j");
        let (addr, server) = serve(&state).await;
        let mut res = sse(&addr, "j").await;
        state.broadcast_event("j", page("j", 1));
        assert!(res.chunk().await.unwrap().is_some());
        let mut one = ws(&addr, "/ws/job/j").await;
        assert_eq!(hear(&mut one).await.unwrap()["type"], "status");
        let mut many = ws(&addr, "/ws").await;
        let sync = tokio::spawn(sync_crawl(addr.clone()));
        while state.crawl.jobs.read().len() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        state.shutdown.send_replace(true);
        assert!(read_to_end(res).await.is_empty());
        assert!(hear(&mut one).await.is_none());
        assert!(hear(&mut many).await.is_none());
        let (status, body) = sync.await.unwrap();
        assert_eq!(
            (status, &body["code"]),
            (503, &json!("service_unavailable"))
        );
        assert!(body["details"]["job_id"].is_string());
        tokio::time::timeout(SOON, server)
            .await
            .expect("serve returns while a client is connected")
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn ws_answers_its_clients() {
        let state = test_state(&ChannelBus::new());
        job(&state, "j");
        let (addr, _server) = serve(&state).await;
        let mut ws = ws(&addr, "/ws").await;
        say(&mut ws, json!({"type": "ping"})).await;
        assert_eq!(hear(&mut ws).await.unwrap()["type"], "pong");
        say(&mut ws, json!({"type": "subscribe", "job_id": "nope"})).await;
        assert_eq!(hear(&mut ws).await.unwrap()["code"], "not_found");
        say(&mut ws, json!({"type": "nope"})).await;
        assert_eq!(hear(&mut ws).await.unwrap()["code"], "bad_request");
        say(&mut ws, json!({"type": "subscribe", "job_id": "j"})).await;
        assert_eq!(
            hear(&mut ws).await.unwrap(),
            json!({"type": "subscribed", "job_id": "j"})
        );
        say(&mut ws, json!({"type": "get_status", "job_id": "j"})).await;
        assert_eq!(
            hear(&mut ws).await.unwrap()["status"]["status"],
            json!("running")
        );
        state.broadcast_event("j", page("j", 7));
        assert_eq!(hear(&mut ws).await.unwrap()["event"]["count"], 7);
        say(&mut ws, json!({"type": "unsubscribe", "job_id": "j"})).await;
        assert_eq!(hear(&mut ws).await.unwrap()["type"], "unsubscribed");
        state.broadcast_event("j", page("j", 8));
        say(&mut ws, json!({"type": "ping"})).await;
        assert_eq!(hear(&mut ws).await.unwrap()["type"], "pong");
    }

    #[tokio::test]
    async fn ws_tells_the_end_of_each_job_once() {
        let state = test_state(&ChannelBus::new());
        for id in ["done", "a", "b"] {
            job(&state, id);
        }
        fail(&state, "done", "boom");
        let (addr, _server) = serve(&state).await;
        let mut ws = ws(&addr, "/ws").await;
        say(&mut ws, json!({"type": "subscribe", "job_id": "done"})).await;
        assert_eq!(hear(&mut ws).await.unwrap()["type"], "subscribed");
        assert_eq!(hear(&mut ws).await.unwrap()["event"]["error"], "boom");
        for id in ["a", "b"] {
            say(&mut ws, json!({"type": "subscribe", "job_id": id})).await;
            assert_eq!(hear(&mut ws).await.unwrap()["type"], "subscribed");
        }
        state.cancel("a").unwrap();
        let end = hear(&mut ws).await.unwrap();
        assert_eq!(
            (&end["job_id"], &end["event"]["error"]),
            (&json!("a"), &json!("cancelled"))
        );
        // The socket goes on for the other jobs.
        state.broadcast_event("a", page("a", 1));
        state.broadcast_event("b", page("b", 2));
        assert_eq!(hear(&mut ws).await.unwrap()["job_id"], "b");
    }

    #[tokio::test]
    async fn job_ws_answers_and_closes_when_its_job_ends() {
        let state = test_state(&ChannelBus::new());
        job(&state, "j");
        let (addr, _server) = serve(&state).await;
        let mut ws1 = ws(&addr, "/ws/job/j").await;
        assert_eq!(hear(&mut ws1).await.unwrap()["type"], "status");
        say(&mut ws1, json!({"type": "ping"})).await;
        assert_eq!(hear(&mut ws1).await.unwrap()["type"], "pong");
        say(&mut ws1, json!({"type": "get_status", "job_id": "j"})).await;
        assert_eq!(hear(&mut ws1).await.unwrap()["type"], "status");
        say(&mut ws1, json!({"type": "subscribe", "job_id": "j"})).await;
        assert_eq!(hear(&mut ws1).await.unwrap()["code"], "bad_request");
        state.cancel("j").unwrap();
        assert_eq!(hear(&mut ws1).await.unwrap()["event"]["type"], "job_failed");
        assert!(hear(&mut ws1).await.is_none());

        // Already over when the client connects.
        let mut ws2 = ws(&addr, "/ws/job/j").await;
        assert_eq!(
            hear(&mut ws2).await.unwrap()["status"]["status"],
            json!("cancelled")
        );
        assert_eq!(hear(&mut ws2).await.unwrap()["event"]["type"], "job_failed");
        assert!(hear(&mut ws2).await.is_none());
    }

    #[tokio::test]
    async fn ws_reads_the_state_again_after_a_lag() {
        let state = test_state(&ChannelBus::new());
        job(&state, "over");
        job(&state, "on");
        let mut ws = WsSession::new(state.clone(), None, None);
        ws.subscriptions
            .extend(["over".to_string(), "on".to_string()]);
        fail(&state, "over", "boom");
        let sent = serde_json::to_value(ws.catch_up_all()).unwrap();
        let sent = sent.as_array().unwrap();
        assert_eq!(sent.len(), 3, "{sent:?}");
        assert!(sent
            .iter()
            .any(|m| m["type"] == "event" && m["event"]["error"] == "boom"));
        assert_eq!(ws.subscriptions, HashSet::from(["on".to_string()]));
    }

    async fn sync_crawl(addr: String) -> (u16, Value) {
        let res = reqwest::Client::new()
            .post(format!("http://{addr}/crawl/sync"))
            .json(&json!({
                "start_urls": ["https://a.test"], "index_uid": "a",
                "meilisearch": {"url": "http://127.0.0.1:9", "api_key": "k"},
            }))
            .send()
            .await
            .unwrap();
        (res.status().as_u16(), res.json().await.unwrap())
    }

    /// The same answer whether the handler is woken by the event or reads
    /// the state first.
    #[tokio::test]
    async fn a_sync_crawl_that_fails_is_an_error() {
        for (cancel, broadcast) in [(false, true), (false, false), (true, true)] {
            let state = test_state(&ChannelBus::new());
            let (addr, _server) = serve(&state).await;
            let call = tokio::spawn(sync_crawl(addr));
            // Wait until the handler listens.
            while state.crawl.event_tx.receiver_count() == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let id = state.crawl.jobs.read().keys().next().unwrap().clone();
            if cancel {
                state.cancel(&id).unwrap();
            } else if broadcast {
                fail(&state, &id, "boom");
            } else {
                state.process_event(&id, &failed(&id, "boom"));
            }
            let (status, body) = tokio::time::timeout(Duration::from_secs(10), call)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(status, 422, "{body}");
            assert_eq!(body["code"], "job_failed");
            assert_eq!(body["details"]["job_id"], json!(id));
            let error = if cancel {
                "The job was cancelled"
            } else {
                "boom"
            };
            assert_eq!(body["error"], error);
        }
    }
}
