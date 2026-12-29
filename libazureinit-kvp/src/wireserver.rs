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

/// Timing settings for [`Client::with_timing`]. All supplied durations
/// must be positive and representable on the monotonic clock.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct ClientTimingOptions {
    /// Maximum time for one [`Client::send`], including requests and retry waits.
    pub total_timeout: Duration,
    /// Optional limit for establishing a connection. By default the request
    /// and remaining total timeouts alone bound this phase.
    pub connect_timeout: Option<Duration>,
    /// Limit per POST, also bounded by the remaining total timeout. Default: 60 seconds.
    pub request_timeout: Duration,
    /// Wait between retryable failures. Default: one second. A delay at least
    /// as long as the remaining budget prevents another attempt.
    pub retry_interval: Duration,
}

impl ClientTimingOptions {
    /// Use the same defaults as [`Client::new`] with an explicit total budget.
    pub const fn new(total_timeout: Duration) -> Self {
        Self {
            total_timeout,
            connect_timeout: None,
            request_timeout: Duration::from_secs(60),
            retry_interval: Duration::from_secs(1),
        }
    }

    fn validate(&self) -> Result<(), Error> {
        let now = Instant::now();
        for (duration, message) in [
            (
                Some(self.total_timeout),
                "total timeout must be positive and representable",
            ),
            (
                self.connect_timeout,
                "connect timeout must be positive and representable",
            ),
            (
                Some(self.request_timeout),
                "request timeout must be positive and representable",
            ),
            (
                Some(self.retry_interval),
                "retry interval must be positive and representable",
            ),
        ] {
            if duration
                .is_some_and(|d| d.is_zero() || now.checked_add(d).is_none())
            {
                return Err(Error::InvalidConfiguration(message));
            }
        }
        Ok(())
    }
}

/// A configuration or delivery error. KVP storage is unaffected.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The sender, health URL, or timeout passed to [`Client::new`] was rejected.
    /// Also returned for invalid settings passed to [`Client::with_timing`].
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
    timing: ClientTimingOptions,
}

impl Client {
    /// Validates the JSON health URL and sender without contacting WireServer.
    /// Proxies and redirects are disabled for direct fabric traffic.
    pub fn new(
        sender: &str,
        health_url: &str,
        total_timeout: Duration,
    ) -> Result<Self, Error> {
        Self::with_timing(
            sender,
            health_url,
            ClientTimingOptions::new(total_timeout),
        )
    }

    /// Builds a client with explicit timing settings for the HTTP
    /// `/provisioning/health` endpoint. Like [`Self::new`], it bypasses proxies
    /// and never follows redirects.
    ///
    /// ```no_run
    /// use std::time::Duration;
    /// use libazureinit_kvp::wireserver::{Client, ClientTimingOptions};
    ///
    /// # fn main() -> Result<(), libazureinit_kvp::wireserver::Error> {
    /// let mut timing = ClientTimingOptions::new(Duration::from_secs(30));
    /// timing.connect_timeout = Some(Duration::from_secs(2));
    /// timing.request_timeout = Duration::from_secs(5);
    /// timing.retry_interval = Duration::from_millis(500);
    /// let client = Client::with_timing("my-agent/1.0", "http://168.63.129.16/provisioning/health", timing)?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn with_timing(
        sender: &str,
        health_url: &str,
        timing: ClientTimingOptions,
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
        timing.validate()?;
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
        let http = Self::http_builder(&timing)
            .default_headers(headers)
            .build()?;
        Ok(Self {
            http,
            endpoint,
            timing,
        })
    }

    fn http_builder(
        timing: &ClientTimingOptions,
    ) -> reqwest::blocking::ClientBuilder {
        reqwest::blocking::Client::builder()
            .connect_timeout(timing.connect_timeout)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
    }

    /// Posts `Ready` for success or `NotReady` for failure or in-progress.
    /// On failure the description is the original encoded report. An HTTP 2xx
    /// acknowledges delivery, not the VM's eventual provisioning outcome.
    ///
    /// Transport errors and HTTP 400/404/410/429/500/503 are retried after the
    /// configured interval if the total budget permits. Each request is capped
    /// by its own timeout and the remaining budget. No pool is accessed and no
    /// other health URL is tried.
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
                        && self.remaining(start)
                            > self.timing.retry_interval =>
                {
                    on_expiry = error;
                    std::thread::sleep(self.timing.retry_interval);
                }
                result => return result,
            }
        }
    }

    fn remaining(&self, start: Instant) -> Duration {
        self.timing.total_timeout.saturating_sub(start.elapsed())
    }

    fn post(
        &self,
        body: &str,
        start: Instant,
        on_expiry: Error,
    ) -> Result<(), Error> {
        let request =
            self.http.post(self.endpoint.clone()).body(body.to_owned());
        let timeout = self.remaining(start).min(self.timing.request_timeout);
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
    fn connect_timeout_expires_while_resolving_the_host() {
        use reqwest::dns::{Name, Resolve, Resolving};
        use std::sync::Arc;

        struct PendingDns;
        impl Resolve for PendingDns {
            fn resolve(&self, _: Name) -> Resolving {
                Box::pin(std::future::pending())
            }
        }

        let mut timing = ClientTimingOptions::new(Duration::from_secs(2));
        timing.connect_timeout = Some(Duration::from_millis(50));
        let http = Client::http_builder(&timing)
            .dns_resolver(Arc::new(PendingDns))
            .build()
            .unwrap();
        let error = http
            .post("http://fabric.invalid/provisioning/health")
            .timeout(timing.total_timeout)
            .send()
            .unwrap_err();
        assert!(error.is_connect() && error.is_timeout(), "{error:?}");
    }

    #[test]
    fn invalid_timing_is_rejected_at_setup() {
        let valid = ClientTimingOptions::new(Duration::from_secs(2));
        for invalid in [Duration::ZERO, Duration::MAX] {
            for timing in [
                ClientTimingOptions {
                    connect_timeout: Some(invalid),
                    ..valid
                },
                ClientTimingOptions {
                    request_timeout: invalid,
                    ..valid
                },
                ClientTimingOptions {
                    retry_interval: invalid,
                    ..valid
                },
            ] {
                let error = Client::with_timing(
                    "agent",
                    "http://127.0.0.1/provisioning/health",
                    timing,
                )
                .unwrap_err();
                assert!(matches!(error, Error::InvalidConfiguration(_)));
            }
        }
    }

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
