// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use libazureinit::config::Config;
use libazureinit::imds::PublicKeys;
use libazureinit::User;
use libazureinit::{
    imds,
    reqwest::{header, Client},
    Provision,
};
use libazureinit_kvp::{
    wireserver::Client as HealthClient, ProvisioningReport, ReportPpsType,
};
use std::env;
use std::time::Duration;

#[tokio::main]
async fn main() {
    let config = Config::default();

    let cli_args: Vec<String> = env::args().collect();
    let mut default_headers = header::HeaderMap::new();
    let user_agent = header::HeaderValue::from_str("azure-init").unwrap();
    default_headers.insert(header::USER_AGENT, user_agent);
    let client = Client::builder()
        .connect_timeout(std::time::Duration::from_secs_f64(
            config.imds.connection_timeout_secs,
        ))
        .default_headers(default_headers)
        .build()
        .unwrap();

    println!();
    println!("**********************************");
    println!("* Beginning functional testing");
    println!("**********************************");
    println!();

    println!("Reporting VM Health to wireserver");
    let endpoint = config.wireserver.health_endpoint.clone();
    let budget =
        Duration::from_secs_f64(config.wireserver.total_retry_timeout_secs);
    let health = tokio::task::spawn_blocking(move || {
        let sender = format!("azure-init v{}", libazureinit::VERSION);
        let vm_id = libazureinit::get_vm_id().unwrap_or_default();
        let report =
            ProvisioningReport::success(&sender, vm_id, ReportPpsType::None);
        HealthClient::new(&sender, &endpoint, budget)?.send(&report)
    })
    .await
    .expect("health report task panicked");
    match health {
        Ok(()) => println!("VM Health successfully reported"),
        Err(err) => {
            println!("Failed to report health: {err:?}");
            return;
        }
    }

    // Simplified version of calling imds::query. Since username is directly
    // given by cli_args below, it is not needed to get instance metadata like
    // how it is done in provision() in main.
    let _ = imds::query(&client, Some(&config), None)
        .await
        .expect("Failed to query IMDS");

    let username = &cli_args[1];

    let keys: Vec<PublicKeys> = vec![
        PublicKeys {
            path: "/path/to/.ssh/keys/".to_owned(),
            key_data: "ssh-rsa test_key_1".to_owned(),
        },
        PublicKeys {
            path: "/path/to/.ssh/keys/".to_owned(),
            key_data: "ssh-rsa test_key_2".to_owned(),
        },
        PublicKeys {
            path: "/path/to/.ssh/keys/".to_owned(),
            key_data: "ssh-rsa test_key_3".to_owned(),
        },
    ];

    Provision::new(
        "my-hostname".to_string(),
        User::new(username, keys),
        config,
        false,
    )
    .provision()
    .expect("Failed to provision host");

    println!("VM successfully provisioned");
    println!();

    println!("**********************************");
    println!("* Functional testing completed successfully!");
    println!("**********************************");
    println!();
}
