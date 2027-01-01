//! Drives the built binary in a throwaway directory: read-only commands on
//! invented data, no network, no codex, no environment inherited.

use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::Path,
    process::{Command, Output, Stdio},
};

use serde_json::{json, Value};
use tempfile::TempDir;

/// An isolated home. `PATH` is an empty directory, so neither `codex` nor
/// `npm` can be found, and the Alfred API is off.
struct Sandbox(TempDir);

impl Sandbox {
    fn new() -> Self {
        let sandbox = Self(tempfile::tempdir().unwrap());
        fs::create_dir(sandbox.path().join("empty-path")).unwrap();
        sandbox
    }

    fn path(&self) -> &Path {
        self.0.path()
    }

    /// `new`, with one report, one line in memory and one recorded run.
    fn with_data() -> Self {
        let sandbox = Self::new();
        let report = json!({
            "run_id": "run-demo",
            "saved_at": "2026-01-02T10:00:00Z",
            "payload": { "recommandations": [{
                "ticker": "ACME.PA", "nom": "Acme Demo", "compte": "Demo account",
                "signal": "CONSERVER", "conviction": "moyenne", "cours_actuel": 12.5, "pru": 10.0
            }]}
        });
        sandbox.write("reports/latest.json", &report);
        sandbox.write("reports/history/demo.json", &report);
        sandbox.write("runtime-state/line-memory.json", &json!({
            "by_ticker": { "ACME.PA": { "name": "Acme Demo", "trend": "stable", "signal_history": [] } }
        }));
        sandbox.write("runtime-state/run-demo.json", &json!({
            "run_id": "run-demo", "status": "completed", "updated_at": "2026-01-02T10:00:00Z"
        }));
        sandbox
    }

    fn write(&self, file: &str, value: &Value) {
        let path = self.path().join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, value.to_string()).unwrap();
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_alfred-cli"));
        command
            .args(args)
            .current_dir(self.path())
            .env_clear()
            .env("PATH", self.path().join("empty-path"))
            .env("HOME", self.path().join("home"))
            .env("APPDATA", self.path().join("home"))
            .env("ALFRED_DATA_DIR", self.path())
            .env("ALFRED_API_ENABLED", "0");
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    /// Output of a command expected to succeed.
    fn json(&self, args: &[&str]) -> Value {
        let output = self.run(args);
        assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
        serde_json::from_slice(&output.stdout).unwrap_or_else(|e| panic!("{args:?}: not JSON: {e}"))
    }

    /// Error of a command expected to fail.
    fn error(&self, args: &[&str]) -> String {
        let output = self.run(args);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        String::from_utf8(output.stderr).unwrap().trim().to_string()
    }
}

#[test]
fn help_is_shown_for_every_usual_spelling() {
    let sandbox = Sandbox::new();
    let help = sandbox.json(&["help"]);
    assert!(help["commands"].as_array().unwrap().iter().any(|c| c == "finary:snapshot-local"));
    for args in [&["--help"][..], &["-h"], &[]] {
        assert_eq!(sandbox.json(args), help, "{args:?}");
    }
}

#[test]
fn a_bad_command_line_fails_on_stderr() {
    let sandbox = Sandbox::new();
    assert_eq!(sandbox.error(&["no-such-command"]), "unknown_command:no-such-command");
    assert_eq!(sandbox.error(&["line:show"]), "ticker_required");
    assert_eq!(sandbox.error(&["reports:latest"]), "latest_report_missing");
}

#[test]
fn saved_data_is_readable() {
    let sandbox = Sandbox::with_data();
    assert_eq!(sandbox.json(&["reports:list"])["count"], 1);
    assert_eq!(sandbox.json(&["reports:latest"])["report"]["run_id"], "run-demo");
    assert_eq!(sandbox.json(&["reports:show", "run-demo"])["source"], "history");
    let lines = sandbox.json(&["line:list"]);
    assert_eq!(lines["lines"][0]["ticker"], "ACME.PA");
    assert_eq!(lines["lines"][0]["last_price"], 12.5);
    assert_eq!(sandbox.json(&["line:show", "acme.pa"])["recommendation"]["nom"], "Acme Demo");
    assert_eq!(sandbox.json(&["line:memory-show"])["entries"][0]["trend"], "stable");
    assert_eq!(sandbox.json(&["run:by-id-local", "run-demo"])["result"]["run"]["status"], "completed");
    for command in ["dashboard:snapshot-local", "dashboard:overview-local", "dashboard:details-local"] {
        assert_eq!(sandbox.json(&[command])["result"]["snapshot"]["runs"][0]["run_id"], "run-demo", "{command}");
    }
}

#[test]
fn settings_are_saved_then_reset() {
    let sandbox = Sandbox::new();
    let initial = sandbox.json(&["runtime:settings-local"])["result"]["settings"].clone();
    sandbox.json(&["runtime:settings-update-local", r#"{"shell_theme": "midnight"}"#]);
    let updated = sandbox.json(&["runtime:settings-local"])["result"]["settings"].clone();
    assert_ne!(updated, initial);
    sandbox.json(&["runtime:settings-reset-local"]);
    assert_eq!(sandbox.json(&["runtime:settings-local"])["result"]["settings"], initial);
}

#[test]
fn local_env_file_is_loaded_from_the_app_root() {
    let sandbox = Sandbox::with_data();
    let root = sandbox.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::write(
        root.join(".alfred.local.env"),
        format!("ALFRED_DATA_DIR={}\n", sandbox.path().display()),
    )
    .unwrap();
    let output = sandbox
        .command(&["reports:list"])
        .env_remove("ALFRED_DATA_DIR")
        .env("APP_ROOT", &root)
        .output()
        .unwrap();
    let listed: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(listed["count"], 1);
}

/// Send `requests` to `alfred-cli --mcp-server …`, return its replies.
fn mcp(command: &mut Command, requests: &[Value]) -> Vec<Value> {
    let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for request in requests {
        writeln!(stdin, "{request}").unwrap();
    }
    drop(stdin);
    let replies = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map(|line| serde_json::from_str(&line.unwrap()).unwrap())
        .collect();
    assert!(child.wait().unwrap().success());
    replies
}

#[test]
fn mcp_server_lists_only_the_requested_tools() {
    let sandbox = Sandbox::new();
    let requests = [
        json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
    ];
    let replies = mcp(&mut sandbox.command(&["--mcp-server", "--tools", "get_line_data, check_coverage"]), &requests);
    let names: Vec<&Value> = replies[1]["result"]["tools"].as_array().unwrap().iter().map(|t| &t["name"]).collect();
    assert_eq!(names, ["get_line_data", "check_coverage"]);
}

/// codex starts the MCP server with `--data-dir` and without our environment:
/// the run session must be read from that directory, or the API refuses every
/// write of the analysis (401).
#[test]
fn mcp_server_writes_carry_the_run_session_of_its_data_dir() {
    let sandbox = Sandbox::new();
    sandbox.write("runtime-state/active-run-session.json", &json!({ "session_id": "session-demo", "expires_at": 0 }));
    let api = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", api.local_addr().unwrap());
    let (request_seen, request) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let (mut stream, _) = api.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let (mut head, mut body_len) = (String::new(), 0);
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if let Some(len) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                body_len = len.trim().parse().unwrap();
            }
            if line.trim().is_empty() {
                break;
            }
            head.push_str(&line);
        }
        reader.read_exact(&mut vec![0; body_len]).unwrap();
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}").unwrap();
        request_seen.send(head.to_ascii_lowercase()).unwrap();
    });

    let call = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
        "name": "persist_shared_insights",
        "arguments": { "ticker": "ACME.PA", "isin": "", "run_id": "", "insights": "{\"moat\":\"demo\"}" }
    }});
    let data_dir = sandbox.path().to_str().unwrap();
    let mut command = sandbox.command(&["--mcp-server", "--data-dir", data_dir]);
    command.env_remove("ALFRED_DATA_DIR").env("ALFRED_API_ENABLED", "1").env("ALFRED_API_URL", url);
    let replies = mcp(&mut command, &[call]);

    assert_eq!(replies.len(), 1);
    let request = request.recv_timeout(std::time::Duration::from_secs(10)).expect("no request reached the API");
    assert!(request.contains("x-run-session: session-demo"), "{request}");
}
