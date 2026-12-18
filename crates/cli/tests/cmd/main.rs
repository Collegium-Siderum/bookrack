// SPDX-License-Identifier: Apache-2.0

//! Command-line integration tests that drive the `bookrack` binary as a child.
//!
//! One binary installs one process environment; this one installs none,
//! and the guard below refuses a module that would.

bookrack_test_support::test_group!("cmd", spec = None);

mod config_effective;
mod config_effective_daemon;
mod config_knobs;
mod config_notices;
mod daemon_log;
mod distill_run_lifecycle;
mod doctor_no_library;
mod dotenv_entry_point;
mod error_rendering;
mod fixed_inventory_gate;
mod harness_selftest;
mod index_profile_ann_constraints;
mod index_profile_apply_paused;
mod index_profile_apply_selection;
mod index_profile_apply_self_check;
mod index_profile_resolution;
mod index_profile_unlisted_models;
mod ingest_no_wait;
mod ingest_rule;
mod init_daemon_online;
mod init_name;
mod init_refusal;
mod interrupted_reset;
mod isolation;
mod knob_inventory_gate;
mod libraries_identity;
mod libraries_list_served;
mod libraries_mount_at_start;
mod libraries_reissue;
mod library_required;
mod library_routing_e2e;
mod listing_names_its_library;
mod offline_write_identity;
mod oneshot_e2e;
mod path_selection_retired;
mod preflight_refusal;
mod proxy_bypass;
mod queue_document_refusal;
mod queue_list_filter;
mod queue_retry;
mod queue_short_id;
mod queue_wait;
mod quit_e2e;
mod registry_absolute_roots;
mod registry_default_retired;
mod registry_forward_compat;
mod removed_commands;
mod retrieval_weak_advisory;
mod root_identity_gate;
mod rpc_e2e;
mod run_ready_line;
mod run_zero_library;
mod sandbox_release;
mod sandbox_rich;
mod sandbox_session;
mod setup_cmd;
mod show_reference;
mod source_scan;
mod status_card_identity;
mod verify_exit_code;
mod version_skew;
