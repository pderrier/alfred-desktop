// The application's module list: the single source for both binaries.
//
// `include!`d at the crate root of the desktop app (`src-tauri/src/main.rs`)
// and of the headless CLI (`alfred-cli/src/main.rs`); `mod` paths resolve from
// this file's directory in both. A module declared here is compiled by both
// binaries, so it cannot use Tauri: what needs Tauri stays in the desktop's
// `main.rs`. Each binary provides `crate::emit_event`.

mod models;

// ── Pre-existing service modules (path-redirected) ──────────────────────────
#[path = "services/local_db_service.rs"]
mod local_db_service;
#[path = "services/local_http.rs"]
mod local_http;
#[path = "services/native_collection.rs"]
mod native_collection;
#[path = "services/native_collection_dispatch.rs"]
mod native_collection_dispatch;
#[path = "services/native_collection_helpers.rs"]
mod native_collection_helpers;
// Finary archived-history accounts / deleted positions / user-hidden accounts.
#[path = "services/finary_account_visibility.rs"]
mod finary_account_visibility;
#[path = "services/finary_valuation.rs"]
mod finary_valuation;
#[path = "services/operation_match.rs"]
mod operation_match;
// Whether a line already analysed is analysed in full again, and the light
// check of the lines that are not.
#[path = "services/force_reanalyse.rs"]
mod force_reanalyse;
#[path = "services/stable_lines.rs"]
mod stable_lines;
#[path = "services/native_line_analysis.rs"]
mod native_line_analysis;
// P2-24 (2026-05-23) — cross-portfolio signal accuracy aggregator.
#[path = "services/signal_accuracy.rs"]
mod signal_accuracy;
// node_bridge_support removed — Playwright/Node replaced by native Rust CDP
#[path = "repositories/sqlite/migrations.rs"]
mod sqlite_migrations;

// ── Extracted domain modules ────────────────────────────────────────────────
// P0-16 (2026-05-23) — `admin_config` deleted, admin visibility now
// uses a server probe (`admin_check_local`) backed by `/admin/check`.
mod agentos_artifacts;
mod alfred_api_client;
mod analysis_ops;
mod bootstrap;
mod card_figures;
mod chat_context;
mod chat_wizard;
mod cli;
mod codex;
mod command_handlers;
mod enrichment;
mod finary;
mod health;
mod helpers;
mod line_memory_view;
mod line_provenance;
mod llm;
mod llm_backend;
mod llm_models;
mod llm_parsing;
mod llm_prompts;
mod llm_usage;
mod mcp_progress_relay;
mod mcp_server;
mod model_text;
mod net;
#[path = "services/macro_briefing.rs"]
mod macro_briefing;
#[path = "services/native_mcp_analysis.rs"]
mod native_mcp_analysis;
#[path = "services/llm_post_processing.rs"]
mod llm_post_processing;
#[path = "services/run_deletion.rs"]
mod run_deletion;
mod openai_client;
mod paths;
mod report;
mod run_index;
mod run_activity;
mod run_narrator;
mod run_progress;
mod run_state;
mod run_state_cache;
mod run_stats;
mod runtime_settings;
mod siwc;
mod slot_gate;
mod storage;
mod storage_cleanup;
mod strategy_context;
mod synthesis_letter;
mod updater;
mod user_memory;

// ── Re-exports for service modules that still use `crate::function_name` ─────
pub use helpers::{debug_log, now_epoch_ms, now_iso_string, pick_json_fields};
pub use local_http::request_http_json;
pub use paths::{resolve_runtime_state_dir, resolve_source_snapshot_store_path};
pub use run_state::{
    load_run_by_id as load_run_by_id_direct, patch_run_state_with as patch_run_state_direct_with,
    set_native_run_stage, update_line_status,
};
pub use runtime_settings::integer_direct as runtime_setting_integer_direct;
pub use storage::write_json_file;
