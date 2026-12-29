// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::time::Duration;

use libazureinit::config::Wireserver;
use libazureinit_kvp::{
    wireserver::{Client, ClientTimingOptions},
    ProvisioningReport,
};

pub(crate) const REPORT_AGENT: &str =
    concat!("Azure-Init/", env!("CARGO_PKG_VERSION"));

pub(crate) async fn send_health_report(
    config: &Wireserver,
    report: &ProvisioningReport,
) -> Result<(), anyhow::Error> {
    let seconds = Duration::try_from_secs_f64;
    let connect = seconds(config.connection_timeout_secs)?;
    let mut timing =
        ClientTimingOptions::new(seconds(config.total_retry_timeout_secs)?);
    timing.connect_timeout = Some(connect);
    timing.request_timeout = seconds(config.read_timeout_secs)?;
    // azure-init has always waited one connection timeout between attempts.
    timing.retry_interval = connect;
    let endpoint = config.health_endpoint.clone();
    let report = report.clone();
    tokio::task::spawn_blocking(move || {
        let sender = format!("azure-init v{}", libazureinit::VERSION);
        Client::with_timing(&sender, &endpoint, timing)?.send(&report)
    })
    .await??;
    Ok(())
}
