// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use libazureinit_kvp::wireserver::{Client, ClientTimingOptions, Error};
use libazureinit_kvp::{ProvisioningReport, ReportPpsType};
use rstest::rstest;
use serde_json::{json, Value};

const SENDER: &str = "afterburn/test";
const BUDGET: Duration = Duration::from_secs(8);
const DEFAULT_TIMING: ClientTimingOptions = ClientTimingOptions::new(BUDGET);

struct Request {
    line: String,
    headers: HashMap<String, String>,
    body: String,
}

fn receive(stream: &mut TcpStream) -> Request {
    let mut reader = BufReader::new(stream);
    let mut lines = (&mut reader).lines().map(Result::unwrap);
    let line = lines.next().unwrap();
    let headers: HashMap<_, _> = lines
        .take_while(|line| !line.is_empty())
        .map(|line| {
            let (key, value) = line.split_once(':').unwrap();
            (key.to_ascii_lowercase(), value.trim().to_owned())
        })
        .collect();
    let mut bytes = vec![0; headers["content-length"].parse().unwrap()];
    reader.read_exact(&mut bytes).unwrap();
    Request {
        line,
        headers,
        body: String::from_utf8(bytes).unwrap(),
    }
}

/// `None` drops the connection before acknowledging the request.
fn exchange(
    report: &ProvisioningReport,
    timing: ClientTimingOptions,
    mut respond: impl FnMut(usize) -> Option<&'static str>,
) -> (Result<(), Error>, Vec<Request>) {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    server.set_nonblocking(true).unwrap();
    let url = format!(
        "http://{}/provisioning/health",
        server.local_addr().unwrap()
    );
    let client = Client::with_timing(SENDER, &url, timing).unwrap();
    thread::scope(|scope| {
        let send = scope.spawn(|| client.send(report));
        let mut requests = Vec::new();
        while !send.is_finished() {
            match server.accept() {
                Ok((mut stream, _)) => {
                    stream.set_read_timeout(Some(BUDGET)).unwrap();
                    requests.push(receive(&mut stream));
                    if let Some(status) = respond(requests.len() - 1) {
                        write!(stream, "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n").unwrap();
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(1))
                }
                Err(e) => panic!("mock accept failed: {e}"),
            }
        }
        (send.join().unwrap(), requests)
    })
}

fn success() -> ProvisioningReport {
    ProvisioningReport::success("recorded-agent", "vm-123", ReportPpsType::None)
}

fn failure() -> ProvisioningReport {
    ProvisioningReport::failure(
        "recorded-agent",
        "vm-123",
        "a|b<&>\"c\r\nd\u{e9}",
        ReportPpsType::None,
    )
    .with_extra("context", "first")
    .with_extra("context", "second")
}

fn assert_delivery(report: &ProvisioningReport, expected: Value) {
    let (result, posts) =
        exchange(report, DEFAULT_TIMING, |_| Some("201 Created"));
    result.unwrap();
    assert_eq!(posts.len(), 1);
    let post = &posts[0];
    assert_eq!(post.line, "POST /provisioning/health HTTP/1.1");
    assert_eq!(post.headers["user-agent"], SENDER);
    assert_eq!(post.headers["x-ms-guest-agent-name"], SENDER);
    assert_eq!(post.headers["content-type"], "application/json");
    assert_eq!(serde_json::from_str::<Value>(&post.body).unwrap(), expected);
}

#[test]
fn success_sends_ready_without_details() {
    assert_delivery(&success(), json!({"state": "Ready"}));
}

#[test]
fn failure_preserves_the_original_report_without_truncation() {
    let report = failure().with_extra("output", "x".repeat(4097));
    assert_delivery(
        &report,
        json!({
            "state": "NotReady",
            "details": { "subStatus": "ProvisioningFailed", "description": report.encode() }
        }),
    );
}

#[test]
fn failure_report_bypasses_environment_proxies() {
    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    proxy.set_nonblocking(true).unwrap();
    let url = format!("http://{}", proxy.local_addr().unwrap());
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "failure_preserves_the_original_report_without_truncation",
        ])
        .env("HTTP_PROXY", &url)
        .env("http_proxy", &url)
        .env("ALL_PROXY", &url)
        .env("all_proxy", &url)
        .env("NO_PROXY", "")
        .env("no_proxy", "")
        .env_remove("REQUEST_METHOD") // CGI mode would itself disable environment proxies.
        .output()
        .unwrap();

    assert!(
        matches!(proxy.accept(), Err(e) if e.kind() == ErrorKind::WouldBlock),
        "the WireServer client connected to the proxy"
    );
    // An --exact filter matching zero tests also exits successfully.
    assert!(
        output.status.success()
            && String::from_utf8_lossy(&output.stdout).contains("1 passed;"),
        "expected the child to run and pass the delivery test: {output:?}"
    );
}

#[test]
fn in_progress_identifies_the_vm() {
    let report = ProvisioningReport::in_progress(
        "recorded-agent",
        "vm-123",
        ReportPpsType::None,
    );
    assert_delivery(
        &report,
        json!({
            "state": "NotReady",
            "details": { "subStatus": "Provisioning", "description": "Provisioning is still in progress for vm_id=vm-123." }
        }),
    );
}

#[test]
fn rejects_invalid_settings_and_non_json_health_routes_at_setup() {
    for url in [
        "not a URL",
        "https://fabric/provisioning/health",
        "http://fabric",
        "http://user:pass@fabric/provisioning/health",
        "http://fabric/provisioning/health#fragment",
        "http://fabric/provisioning/health?comp=health",
        "http://fabric/machine?comp=health",
        "http://fabric/machine/?comp=health",
    ] {
        assert!(
            matches!(
                Client::new(SENDER, url, BUDGET),
                Err(Error::InvalidConfiguration(_))
            ),
            "{url}"
        );
    }
    for (sender, total_timeout) in [
        ("", BUDGET),
        (" agent ", BUDGET),
        ("a\nb", BUDGET),
        (SENDER, Duration::ZERO),
        (SENDER, Duration::MAX),
    ] {
        assert!(matches!(
            Client::new(
                sender,
                "http://fabric/provisioning/health",
                total_timeout
            ),
            Err(Error::InvalidConfiguration(_))
        ));
    }
}

#[rstest]
#[case::bad_request(Some("400 Bad Request"))]
#[case::not_found(Some("404 Not Found"))]
#[case::gone(Some("410 Gone"))]
#[case::too_many_requests(Some("429 Too Many Requests"))]
#[case::internal_server_error(Some("500 Internal Server Error"))]
#[case::service_unavailable(Some("503 Service Unavailable"))]
#[case::dropped_connection(None)]
fn retry_replays_the_same_post(#[case] first: Option<&'static str>) {
    let replies = [first, Some("204 No Content")];
    let (result, posts) = exchange(&failure(), DEFAULT_TIMING, |i| replies[i]);
    result.unwrap();
    assert_eq!(posts.len(), 2);
    assert_eq!(posts[0].line, posts[1].line);
    assert_eq!(posts[0].body, posts[1].body);
}

#[rstest]
#[case("401 Unauthorized", 401, BUDGET)]
#[case("403 Forbidden", 403, BUDGET)]
#[case("405 Method Not Allowed", 405, BUDGET)]
#[case("501 Not Implemented", 501, BUDGET)]
#[case("302 Found\r\nLocation: /other", 302, BUDGET)]
#[case::http_503_no_time_to_retry(
    "503 Service Unavailable",
    503,
    Duration::from_secs(1)
)]
fn returns_status_without_another_post(
    #[case] response: &'static str,
    #[case] code: u16,
    #[case] budget: Duration,
) {
    let (result, posts) =
        exchange(&success(), ClientTimingOptions::new(budget), |_| {
            Some(response)
        });
    assert!(
        matches!(result, Err(Error::HttpStatus { status, .. }) if status.as_u16() == code)
    );
    assert_eq!(posts.len(), 1);
}

#[test]
fn a_retry_uses_the_remaining_budget_not_a_fresh_timeout() {
    let (result, posts) = exchange(
        &success(),
        ClientTimingOptions::new(Duration::from_secs(2)),
        |i| match i {
            0 => Some("503 Service Unavailable"),
            1 => {
                // After the one-second retry wait, the client must time out before this disconnect.
                thread::sleep(Duration::from_millis(1500));
                None
            }
            _ => panic!("unexpected retry after the deadline"),
        },
    );
    assert!(
        matches!(&result, Err(Error::Http(error)) if error.is_timeout()),
        "{result:?}"
    );
    assert_eq!(posts.len(), 2);
}

#[test]
fn configured_retry_interval_is_independent_of_the_connect_timeout() {
    let mut timing = ClientTimingOptions::new(Duration::from_millis(900));
    timing.connect_timeout = Some(Duration::from_secs(2));
    timing.retry_interval = Duration::from_millis(50);
    let mut first = None;
    let (result, posts) = exchange(&failure(), timing, |i| match i {
        0 => {
            first = Some(Instant::now());
            Some("503 Service Unavailable")
        }
        1 => {
            assert!(first.unwrap().elapsed() >= timing.retry_interval);
            Some("201 Created")
        }
        _ => panic!("unexpected extra retry"),
    });
    result.unwrap();
    assert_eq!(posts.len(), 2);
    assert_eq!(posts[0].body, posts[1].body);
}

#[test]
fn stalled_post_hits_its_request_timeout_before_the_total_budget() {
    let mut timing = ClientTimingOptions::new(BUDGET);
    timing.request_timeout = Duration::from_millis(200);
    timing.retry_interval = BUDGET;
    let (result, posts) = exchange(&success(), timing, |_| {
        thread::sleep(Duration::from_millis(500));
        None
    });
    assert!(
        matches!(&result, Err(Error::Http(error)) if error.is_timeout()),
        "{result:?}"
    );
    assert_eq!(posts.len(), 1);
}
