use std::time::Duration;

use anyhow::{Context, Result};
use reqwest::{Client, StatusCode};
use serde::de::DeserializeOwned;

use crate::config::AuthCredential;
use crate::error::CodedError;
use crate::types::ApiError;

/// How long an ordinary request may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(300);

/// `/crawl/sync` answers when the crawl ends, or gives up after an hour: a
/// bit more, so its own answer always arrives first.
const SYNC_CRAWL_TIMEOUT: Duration = Duration::from_secs(3660);

pub struct ApiClient {
    client: Client,
    /// Event streams last as long as their job: no total timeout.
    stream_client: Client,
    pub base_url: String,
    auth: Option<AuthCredential>,
}

impl ApiClient {
    pub fn new(base_url: &str, auth: Option<AuthCredential>) -> Self {
        Self::with_timeout(base_url, auth, REQUEST_TIMEOUT)
    }

    fn with_timeout(base_url: &str, auth: Option<AuthCredential>, timeout: Duration) -> Self {
        let builder = || Client::builder().connect_timeout(Duration::from_secs(10));
        let client = builder()
            .timeout(timeout)
            .build()
            .expect("Failed to create HTTP client");
        let stream_client = builder().build().expect("Failed to create HTTP client");

        Self {
            client,
            stream_client,
            base_url: base_url.trim_end_matches('/').to_string(),
            auth,
        }
    }

    fn apply_auth(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.auth {
            Some(AuthCredential::ApiKey(key)) => req.header("X-API-Key", key),
            None => req,
        }
    }

    pub async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let url = format!("{}{}", self.base_url, path);
        let req = self.client.get(&url);
        let req = self.apply_auth(req);

        let response = req
            .send()
            .await
            .context("Failed to connect to API server")?;

        if response.status().is_success() {
            response.json().await.context("Failed to parse response")
        } else {
            self.handle_error(response).await
        }
    }

    pub async fn post<B: serde::Serialize, T: DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T> {
        let url = format!("{}{}", self.base_url, path);
        let req = self.client.post(&url).json(body);
        let req = self.apply_auth(req);

        let response = req
            .send()
            .await
            .context("Failed to connect to API server")?;

        if response.status().is_success() {
            response.json().await.context("Failed to parse response")
        } else {
            self.handle_error(response).await
        }
    }

    /// `POST /crawl/sync`: waits for the crawl to end.
    pub async fn post_crawl_sync<B: serde::Serialize, T: DeserializeOwned>(
        &self,
        body: &B,
    ) -> Result<T> {
        let url = format!("{}/crawl/sync", self.base_url);
        let req = self.client.post(&url).json(body);
        let req = self.apply_auth(req).timeout(SYNC_CRAWL_TIMEOUT);

        let response = match req.send().await {
            Ok(response) => response,
            Err(e) if e.is_connect() => {
                return Err(e).context("Failed to connect to API server");
            }
            Err(e) => {
                return Err(e).context(
                    "Lost the connection while waiting for the crawl. It may still be \
                     running: check `scrapix jobs` before starting it again",
                );
            }
        };

        if response.status().is_success() {
            response.json().await.context("Failed to parse response")
        } else {
            self.handle_error(response).await
        }
    }

    pub async fn post_raw<B: serde::Serialize>(&self, path: &str, body: &B) -> Result<String> {
        let url = format!("{}{}", self.base_url, path);
        let req = self.client.post(&url).json(body);
        let req = self.apply_auth(req);

        let response = req
            .send()
            .await
            .context("Failed to connect to API server")?;

        if response.status().is_success() {
            response.text().await.context("Failed to read response")
        } else {
            self.handle_error(response).await
        }
    }

    pub async fn post_form<T: DeserializeOwned>(
        &self,
        path: &str,
        form: &[(&str, &str)],
    ) -> Result<T> {
        let url = format!("{}{}", self.base_url, path);
        let req = self.client.post(&url).form(form);

        let response = req
            .send()
            .await
            .context("Failed to connect to API server")?;

        if response.status().is_success() {
            response.json().await.context("Failed to parse response")
        } else {
            self.handle_error(response).await
        }
    }

    pub async fn patch<B: serde::Serialize, T: DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T> {
        let url = format!("{}{}", self.base_url, path);
        let req = self.client.patch(&url).json(body);
        let req = self.apply_auth(req);

        let response = req
            .send()
            .await
            .context("Failed to connect to API server")?;

        if response.status().is_success() {
            response.json().await.context("Failed to parse response")
        } else {
            self.handle_error(response).await
        }
    }

    pub async fn delete<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let url = format!("{}{}", self.base_url, path);
        let req = self.client.delete(&url);
        let req = self.apply_auth(req);

        let response = req
            .send()
            .await
            .context("Failed to connect to API server")?;

        if response.status().is_success() {
            response.json().await.context("Failed to parse response")
        } else {
            self.handle_error(response).await
        }
    }

    pub async fn delete_no_body(&self, path: &str) -> Result<()> {
        let url = format!("{}{}", self.base_url, path);
        let req = self.client.delete(&url);
        let req = self.apply_auth(req);

        let response = req
            .send()
            .await
            .context("Failed to connect to API server")?;

        if response.status().is_success() {
            Ok(())
        } else {
            self.handle_error(response).await
        }
    }

    /// The raw chunks of a job's event stream, until it ends or fails.
    pub async fn stream_events(
        &self,
        job_id: &str,
    ) -> Result<impl futures::Stream<Item = Result<Vec<u8>>>> {
        let url = format!("{}/job/{}/events", self.base_url, job_id);
        let req = self.stream_client.get(&url);
        let req = self.apply_auth(req);

        // The headers come at once, only the body lasts.
        let response = tokio::time::timeout(REQUEST_TIMEOUT, req.send())
            .await
            .context("The API server did not answer")?
            .context("Failed to connect to API server")?;

        if !response.status().is_success() {
            return self.handle_error(response).await;
        }

        Ok(futures::stream::unfold(
            response,
            |mut response| async move {
                match response.chunk().await {
                    Ok(Some(chunk)) => Some((Ok(chunk.to_vec()), response)),
                    Ok(None) => None,
                    Err(e) => Some((Err(anyhow::anyhow!("Stream error: {}", e)), response)),
                }
            },
        ))
    }

    async fn handle_error<T>(&self, response: reqwest::Response) -> Result<T> {
        let status = response.status();
        let (code, message) = match response.json::<ApiError>().await {
            Ok(error) => (
                error.code.clone(),
                format!("{}: {}", error.code, error.error),
            ),
            Err(_) => (
                String::new(),
                format!("Request failed with status {}", status),
            ),
        };
        Err(if status == StatusCode::UNAUTHORIZED {
            CodedError::auth(message).into()
        } else if status == StatusCode::BAD_REQUEST || code == "validation_error" {
            CodedError::validation(message).into()
        } else {
            anyhow::anyhow!(message)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use wiremock::matchers::path;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn the_request_timeout_spares_sync_crawls_and_event_streams() {
        let server = MockServer::start().await;
        for at in ["/health", "/crawl/sync", "/job/j1/events"] {
            Mock::given(path(at))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json("done")
                        .set_delay(Duration::from_millis(600)),
                )
                .mount(&server)
                .await;
        }
        let client = ApiClient::with_timeout(&server.uri(), None, Duration::from_millis(200));

        assert!(client.get::<String>("/health").await.is_err());
        let answer: String = client.post_crawl_sync(&()).await.unwrap();
        assert_eq!(answer, "done");
        let chunks: Vec<_> = client.stream_events("j1").await.unwrap().collect().await;
        assert!(chunks.iter().all(Result::is_ok));
    }
}
