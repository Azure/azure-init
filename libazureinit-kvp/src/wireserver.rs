// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Blocking JSON provisioning-health delivery to Azure WireServer.
//!
//! The caller supplies its agent/version, the full HTTP `/provisioning/health`
//! URL, and a total time budget. No KVP pool, tracing subscriber, or endpoint
//! discovery is required. In an async program, construct, use, and drop this
//! client in a blocking worker, not inside the async runtime.
//!
//! ```no_run
//! use std::time::Duration;
//! use libazureinit_kvp::{wireserver::Client, ProvisioningReport, ReportPpsType};
//!
//! # fn main() -> Result<(), libazureinit_kvp::wireserver::Error> {
//! let agent = "my-agent/1.0";
//! let client = Client::new(agent, "http://168.63.129.16/provisioning/health",
//!                          Duration::from_secs(30))?;
//! let report = ProvisioningReport::failure(agent, "vm-id", "setup failed", ReportPpsType::None);
//! client.send(&report)?;
//! # Ok(())
//! # }
//! ```

use std::time::{Duration, Instant};

use reqwest::header::{HeaderMap, HeaderValue, CONTENT_TYPE, USER_AGENT};
use reqwest::{StatusCode, Url};
use serde_json::json;

use crate::{ProvisioningReport, ReportResult};

const REQUEST_LIMIT: Duration = Duration::from_secs(60);
const RETRY_DELAY: Duration = Duration::from_secs(1);

/// A configuration or delivery error. KVP storage is unaffected.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The sender, health URL, or timeout passed to [`Client::new`] was rejected.
    #[error("invalid WireServer configuration: {0}")]
    InvalidConfiguration(&'static str),
    /// The HTTP client could not be built, or a request failed or timed out.
    #[error("WireServer HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),
    /// WireServer returned a non-2xx response.
    #[error("WireServer {url} returned HTTP {status}")]
    HttpStatus {
        /// The health endpoint that returned the response.
        url: Url,
        /// The non-success status returned by WireServer.
        status: StatusCode,
    },
    /// The time budget expired before the first request could start.
    /// If retry time runs out after an attempt, `send` returns its last error instead.
    #[error("WireServer delivery deadline expired")]
    Deadline,
}

impl Error {
    fn retryable(&self) -> bool {
        match self {
            Self::Http(error) => !error.is_builder(),
            Self::HttpStatus { status, .. } => {
                matches!(status.as_u16(), 400 | 404 | 410 | 429 | 500 | 503)
            }
            _ => false,
        }
    }
}

/// HTTP-only client. Reuse an instance to send multiple reports.
#[derive(Clone, Debug)]
pub struct Client {
    http: reqwest::blocking::Client,
    endpoint: Url,
    timeout: Duration,
}

impl Client {
    /// Validates the JSON health URL and sender without contacting WireServer.
    /// Proxies and redirects are disabled for direct fabric traffic.
    pub fn new(
        sender: &str,
        health_url: &str,
        timeout: Duration,
    ) -> Result<Self, Error> {
        let endpoint = Url::parse(health_url).map_err(|_| {
            Error::InvalidConfiguration("expected an absolute HTTP health URL")
        })?;
        if endpoint.scheme() != "http"
            || endpoint.path() != "/provisioning/health"
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
        {
            return Err(Error::InvalidConfiguration(
                "expected an HTTP /provisioning/health URL without credentials, query, or fragment",
            ));
        }
        if timeout.is_zero() || Instant::now().checked_add(timeout).is_none() {
            return Err(Error::InvalidConfiguration(
                "timeout must be positive and representable",
            ));
        }
        if sender.is_empty() || sender.trim() != sender {
            return Err(Error::InvalidConfiguration(
                "expected a nonempty sender without surrounding whitespace",
            ));
        }
        let sender = HeaderValue::from_str(sender).map_err(|_| {
            Error::InvalidConfiguration("invalid sender header")
        })?;
        let mut headers = HeaderMap::new();
        headers.insert(USER_AGENT, sender.clone());
        headers.insert("x-ms-guest-agent-name", sender);
        headers
            .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        let http = reqwest::blocking::Client::builder()
            .default_headers(headers)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()?;
        Ok(Self {
            http,
            endpoint,
            timeout,
        })
    }

    /// Posts `Ready` for success or `NotReady` for failure or in-progress.
    /// On failure the description is the original encoded report. An HTTP 2xx
    /// acknowledges delivery, not the VM's eventual provisioning outcome.
    ///
    /// Transport errors and HTTP 400/404/410/429/500/503 are retried after one
    /// second if the total budget permits. Each request is capped at 60 seconds
    /// and the remaining budget. No pool is accessed and no other URL is tried.
    /// If there is no time to start a retry, the previous error is returned.
    /// If a retry starts and times out, its transport error is returned instead.
    pub fn send(&self, report: &ProvisioningReport) -> Result<(), Error> {
        let start = Instant::now();
        let body = health_json(report);
        let mut on_expiry = Error::Deadline;
        loop {
            match self.post(&body, start, on_expiry) {
                Err(error)
                    if error.retryable()
                        && self.remaining(start) > RETRY_DELAY =>
                {
                    on_expiry = error;
                    std::thread::sleep(RETRY_DELAY);
                }
                result => return result,
            }
        }
    }

    fn remaining(&self, start: Instant) -> Duration {
        self.timeout.saturating_sub(start.elapsed())
    }

    fn post(
        &self,
        body: &str,
        start: Instant,
        on_expiry: Error,
    ) -> Result<(), Error> {
        let request =
            self.http.post(self.endpoint.clone()).body(body.to_owned());
        let timeout = self.remaining(start).min(REQUEST_LIMIT);
        if timeout.is_zero() {
            return Err(on_expiry);
        }
        let status = request.timeout(timeout).send()?.status();
        if status.is_success() {
            Ok(())
        } else {
            Err(Error::HttpStatus {
                url: self.endpoint.clone(),
                status,
            })
        }
    }
}

fn health_json(report: &ProvisioningReport) -> String {
    let (substatus, description) = match report.result() {
        ReportResult::Success => {
            return json!({ "state": "Ready" }).to_string()
        }
        ReportResult::Error => ("ProvisioningFailed", report.encode()),
        ReportResult::InProgress => (
            "Provisioning",
            format!(
                "Provisioning is still in progress for vm_id={}.",
                report.vm_id()
            ),
        ),
    };
    json!({
        "state": "NotReady",
        "details": { "subStatus": substatus, "description": description },
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_budget_preserves_the_last_attempt_error_if_any() {
        let budget = Duration::from_secs(1);
        let client = Client::new(
            "agent",
            "http://127.0.0.1/provisioning/health",
            budget,
        )
        .unwrap();
        let start = Instant::now() - budget;
        let error = client.post("{}", start, Error::Deadline).unwrap_err();
        assert!(matches!(error, Error::Deadline));
        assert!(!error.retryable());

        let previous = Error::HttpStatus {
            url: client.endpoint.clone(),
            status: StatusCode::SERVICE_UNAVAILABLE,
        };
        assert!(matches!(
            client.post("{}", start, previous),
            Err(Error::HttpStatus {
                status: StatusCode::SERVICE_UNAVAILABLE,
                ..
            })
        ));
    }
}
