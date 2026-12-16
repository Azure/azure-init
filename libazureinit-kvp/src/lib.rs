// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Read and write Hyper-V KVP metadata, and report health to Azure WireServer.
//!
//! KVP (Key-Value Pair) data exchange lets a VM share small text records with
//! its host without network connectivity. KVP operations use the local
//! pool files, normally in `/var/lib/hyperv`. The Hyper-V daemon and kernel
//! handle transport; writing a file does not itself notify the host.
//!
//! # Choose an API
//! - [`DiagnosticWriter`] emits operations and observations, handling
//!   timestamps, compression and splitting long payloads into records.
//! - [`DiagnosticReader`] reads native and cloud-init diagnostics, provisioning
//!   reports, and unrecognized records as [`Entry`] values.
//! - [`report_success`], [`report_failure`], and [`report_in_progress`] publish
//!   one replaceable provisioning state. Use [`ProvisioningReport`] and
//!   [`write_report`] for additional context or to reuse a report across
//!   transports.
//! - [`wireserver::Client`] sends a report to the JSON health endpoint over HTTP.
//!   Sending never accesses a pool, and writing a pool never sends HTTP.
//! - [`KvpPoolStore`] reads and writes ordinary key/value records. Use
//!   [`insert`](KvpPoolStore::insert) to update a key, or
//!   [`append`](KvpPoolStore::append) to preserve duplicates.
//!
//! Use [`KvpPool::Guest`] for guest-produced telemetry and [`PoolMode::Safe`]
//! for host-readable writes. [`KvpPool::AutoExternal`] contains host-provided
//! data. The selected directory must exist and permit the requested file I/O;
//! [`KvpPoolStore::new_in`] selects an alternate directory.
//!
//! # Emit Telemetry
//!
//! ```no_run
//! use libazureinit_kvp::{
//!     DiagnosticWriter, Encoding, KvpPool, KvpPoolStore, Outcome, PoolMode,
//! };
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let store = KvpPoolStore::new(KvpPool::Guest, PoolMode::Safe)?;
//! let writer = DiagnosticWriter::new(
//!     store,
//!     "azure-init/0.1.1",
//!     "3f2504e0-4f89-41d3-9a0c-0305e82c3301",
//! )?;
//! writer.emit_event(
//!     "imds", "metadata retrieved", None, Some(Outcome::Ok), None,
//! )?;
//! writer.emit_event(
//!     "os:release", std::fs::read("/etc/os-release")?,
//!     Some(Encoding::ZlibB64), None, None,
//! )?;
//! # Ok(())
//! # }
//! ```
//!
//! # Report Provisioning
//!
//! Reserve the report key before provisioning, then replace it with the final
//! result. These APIs write local KVP data, not HTTP health requests.
//!
//! ```no_run
//! use libazureinit_kvp::{
//!     report_in_progress, report_success, KvpPool, KvpPoolStore, PoolMode,
//!     ReportPpsType,
//! };
//!
//! # fn main() -> Result<(), libazureinit_kvp::KvpError> {
//! let store = KvpPoolStore::new(KvpPool::Guest, PoolMode::Safe)?;
//! let agent = "my-agent/1.0";
//! let vm_id = "vm-123";
//! report_in_progress(&store, agent, vm_id, ReportPpsType::None)?;
//! report_success(&store, agent, vm_id, ReportPpsType::None)?;
//! # Ok(())
//! # }
//! ```
//!
//! The CLI provides `report-in-progress`, `report-success`, and `report-failure`.
//! Its report commands use [`ProvisioningReport`] to support additional context.
//!
//! # Format References
//! The [KVP contract] describes pool files and Hyper-V interfaces. The
//! [diagnostics contract] describes record fields and encodings for consumers
//! that read telemetry independently of this library.
//!
//! [KVP contract]: https://github.com/Azure/azure-init/blob/main/doc/kvp.md
//! [diagnostics contract]: https://github.com/Azure/azure-init/blob/main/doc/diagnostics.md

mod cli;
mod diagnostics;
mod error;
mod report;
mod store;
mod timestamp;
mod vm_id;
pub mod wireserver;

pub use cli::run;
pub use diagnostics::{
    DecodeError, Diagnostic, DiagnosticEvent, DiagnosticFinish, DiagnosticKey,
    DiagnosticPayload, DiagnosticReader, DiagnosticStart, DiagnosticWriter,
    DurationPrecision, Encoding, Entry, Kind, Outcome, RawKeyValue,
    TimestampPrecision, DIAGNOSTIC_VERSION_ID, MAX_CHUNK_BYTES,
};
pub use error::KvpError;
pub use report::{
    report_failure, report_in_progress, report_success, write_report,
    ProvisioningReport, ReportPpsType, ReportResult, PROVISIONING_REPORT_KEY,
};
pub use store::{KvpPool, KvpPoolStore, PoolMode};
