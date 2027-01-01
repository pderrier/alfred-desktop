//! Process startup steps shared by the desktop app and the headless CLI.

use std::path::PathBuf;

use anyhow::{anyhow, Result};

use crate::{alfred_api_client, mcp_server, paths};

/// Load env vars from `.alfred.local.env` (repo root) if it exists.
/// Only sets vars that are not already set in the environment.
pub fn load_local_env() {
    let ancestor = |path: PathBuf| path.ancestors().nth(3).map(PathBuf::from);
    let candidates = [
        std::env::var("APP_ROOT").ok().map(PathBuf::from),
        std::env::current_exe().ok().and_then(ancestor),
        std::env::current_dir().ok(),
        // Dev layout: <repo root>/apps/<app>/src-tauri
        std::env::current_dir().ok().and_then(ancestor),
    ];
    let Some(env_path) = candidates
        .into_iter()
        .flatten()
        .map(|dir| dir.join(".alfred.local.env"))
        .find(|path| path.exists())
    else {
        return;
    };
    let Ok(content) = std::fs::read_to_string(&env_path) else {
        return;
    };
    for (key, value) in parse_env_file(&content) {
        if std::env::var(key).is_err() {
            std::env::set_var(key, value);
        }
    }
    crate::debug_log(&format!("loaded env from {}", env_path.display()));
}

fn parse_env_file(content: &str) -> Vec<(&str, &str)> {
    content
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.trim(), value.trim()))
        .filter(|(key, _)| !key.is_empty())
        .collect()
}

/// True when this process was started as the stdio MCP server that codex
/// spawns for its tool calls (`codex.rs` re-runs the current executable).
pub fn is_mcp_server(args: &[String]) -> bool {
    args.iter().any(|arg| arg == "--mcp-server")
}

/// Serve MCP over stdio until the client disconnects.
pub fn run_mcp_server(args: &[String]) -> Result<()> {
    let data_dir = flag_value(args, "--data-dir").map(PathBuf::from).unwrap_or_else(|| {
        paths::resolve_runtime_state_dir()
            .parent()
            .unwrap_or(std::path::Path::new("."))
            .to_path_buf()
    });
    // Pin the run-session bridge dir for this MCP subprocess to
    // `<data-dir>/runtime-state` — the SAME absolute path the main process
    // writes `active-run-session.json` to (it uses
    // `resolve_runtime_state_dir()`, and codex.rs spawns us with
    // `--data-dir = resolve_runtime_state_dir().parent()`). Without this the
    // subprocess has no active run session, `apply_auth` omits
    // `X-Run-Session`, and every codex `persist_*` write is refused with 401
    // and silently swallowed.
    alfred_api_client::set_mcp_runtime_state_dir(data_dir.join("runtime-state"));
    let served = match tool_filter(args) {
        Some(filter) => mcp_server::run_stdio_server_filtered(data_dir, filter),
        None => mcp_server::run_stdio_server(data_dir),
    };
    served.map_err(|error| anyhow!("mcp_server_failed:{error}"))
}

fn tool_filter(args: &[String]) -> Option<Vec<String>> {
    flag_value(args, "--tools")
        .map(|tools| tools.split(',').map(|tool| tool.trim().to_string()).collect())
}

/// The argument following `flag`.
fn flag_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.windows(2).find(|pair| pair[0] == flag).map(|pair| pair[1].as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|arg| arg.to_string()).collect()
    }

    #[test]
    fn env_file_keeps_assignments_and_skips_the_rest() {
        let parsed = parse_env_file("# comment\n\n A = 1 \nURL=https://x.test/?a=b\n=orphan\nnot-an-assignment\n");
        assert_eq!(parsed, vec![("A", "1"), ("URL", "https://x.test/?a=b")]);
    }

    #[test]
    fn mcp_server_flags_are_read_from_the_arguments() {
        let argv = args(&["alfred", "--mcp-server", "--data-dir", "/d", "--tools", "a, b"]);
        assert!(is_mcp_server(&argv));
        assert_eq!(flag_value(&argv, "--data-dir"), Some("/d"));
        assert_eq!(tool_filter(&argv), Some(args(&["a", "b"])));
        assert!(!is_mcp_server(&args(&["alfred", "health"])));
        assert_eq!(tool_filter(&args(&["alfred", "--mcp-server"])), None);
    }
}
