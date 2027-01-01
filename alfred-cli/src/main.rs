//! Alfred CLI — standalone headless binary (no Tauri/GTK/WebKit dependencies).
//!
//! Same application as the desktop, without a window: every domain module
//! comes from `src-tauri/src/app_modules.rs`, the list the desktop compiles.
//! Nothing but the entry point is declared here.

// Shared modules also hold what only the desktop's window calls (chat,
// licence, updater…). Code no binary uses is reported by the desktop build,
// which compiles the same files with this lint on.
#![allow(dead_code)]

include!("../../src-tauri/src/app_modules.rs");

/// The desktop forwards events to its window. Without one, nobody listens.
pub fn emit_event(_event: &str, _payload: serde_json::Value) {}

fn run(mut args: Vec<String>) -> anyhow::Result<()> {
    bootstrap::load_local_env();
    if bootstrap::is_mcp_server(&args) {
        return bootstrap::run_mcp_server(&args);
    }
    if matches!(args.get(1).map(String::as_str), None | Some("-h" | "--help")) {
        args = vec!["alfred-cli".to_string(), "help".to_string()];
    }
    cli::run(&args)
}

fn main() {
    if let Err(error) = run(std::env::args().collect()) {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
