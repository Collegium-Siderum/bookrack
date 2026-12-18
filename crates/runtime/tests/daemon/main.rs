// SPDX-License-Identifier: Apache-2.0

//! Daemon integration tests that install `ProcessEnv::daemon()`.
//!
//! One binary installs one process environment, so every module here
//! installs this spec and no other; the guard below holds the line.

#[path = "../common/mod.rs"]
mod common;

bookrack_test_support::test_group!("daemon", spec = Some("ProcessEnv::daemon()"));

mod control_error_codes;
mod control_minimal;
mod control_writes;
mod crash_replay;
mod daemon_config;
mod daemon_identity;
mod daemon_lifecycle;
mod doctor_gather;
mod dry_run_legs;
mod eager_mount;
mod glean_submit;
mod host_reads;
mod identity_manifest_refusal;
mod library_create;
mod library_key_declaration;
mod library_methods;
mod library_required;
mod maintenance_queue_serial;
mod mcp_endpoint;
mod metadata_write_reports;
mod multi_library_params;
mod papers_maintenance;
mod papers_metadata_writes;
mod primary_retired;
mod queue_announcements;
mod queue_document_gate;
mod queue_failure_problem;
mod queue_lifecycle;
mod queue_retry;
mod rerank_slots;
mod retired_hold;
mod routed_diagnostics;
mod rule_job;
mod rule_submit;
mod runtime_mount;
mod search_ann_overrides;
mod search_backend_failure;
mod skip_and_degrade;
mod submit_library_routing;
mod unknown_library_is_symmetric;
mod unmounted_records;
mod unusable_vector_ingest;
mod vector_reset_failure;
mod vector_write_reports;
mod worker_progress;
mod workerless_dispatch;
mod write_alongside_job;
mod write_reply_names_library;
mod zero_library;
