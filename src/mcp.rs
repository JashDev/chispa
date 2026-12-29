//! `chispa mcp`: an MCP server over stdio, so an agent (Claude Code or any MCP client) drives chispa
//! as tools instead of shelling out and parsing text. Each tool runs the matching `chispa … --json`
//! command in the project and returns its JSON.

use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::process::Command;

fn tools() -> Value {
    let repo = json!({ "type": "string", "description": "Absolute path of the Flutter project. Default: the server's working directory." });
    json!([
        { "name": "chispa_up", "description": "Start the app in the background on a free device (reuses the cached native binary when native code did not change; boots a free simulator when every booted one is taken). Returns device, platform and launch time. Call once; then edit files and call chispa_apply.",
          "inputSchema": { "type": "object", "properties": {
              "repo": repo, "platform": { "type": "string", "enum": ["any", "android", "iphone"], "description": "Default any: a free iOS simulator first." },
              "device": { "type": "string", "description": "A specific device id." },
              "rebuild": { "type": "boolean", "description": "Ignore the cached binary and build." } } } },
        { "name": "chispa_apply", "description": "After editing a batch of Dart files: wait for code generation if needed, hot reload or restart as the change requires, and return whether it applied, compile errors the app logged, and analyzer diagnostics of the changed files (when the analyzer is warm).",
          "inputSchema": { "type": "object", "properties": { "repo": repo, "analyze": { "type": "boolean", "description": "Include diagnostics (default true; only if the analyzer daemon is running)." } } } },
        { "name": "chispa_check", "description": "The project's guardrails, static analysis (warm analyzer: about a second after the first run) and only the tests affected by changes since the last check. Returns steps, failures and diagnostics.",
          "inputSchema": { "type": "object", "properties": { "repo": repo,
              "all": { "type": "boolean", "description": "Run every test." },
              "tests": { "type": "boolean", "description": "Default true." }, "analyze": { "type": "boolean", "description": "Default true." } } } },
        { "name": "chispa_logs", "description": "App and chispa log lines since a cursor. Pass the `next` from the previous call to read only new lines.",
          "inputSchema": { "type": "object", "properties": { "repo": repo, "since": { "type": "integer", "description": "Cursor; default 0 (everything kept, up to 5,000 lines)." } } } },
        { "name": "chispa_status", "description": "Whether the app session is running, on which device, its VM service URI and log cursor.",
          "inputSchema": { "type": "object", "properties": { "repo": repo } } },
        { "name": "chispa_restart", "description": "Force a hot restart (resets app state).",
          "inputSchema": { "type": "object", "properties": { "repo": repo } } },
        { "name": "chispa_down", "description": "Stop the app session and free its device.",
          "inputSchema": { "type": "object", "properties": { "repo": repo } } }
    ])
}

fn args_for(name: &str, a: &Value) -> Option<Vec<String>> {
    let flag = |k: &str| a[k].as_bool();
    let mut v: Vec<String> = match name {
        "chispa_up" => {
            let mut v = vec!["up".to_string()];
            match a["platform"].as_str() {
                Some("android") => v.push("--android".into()),
                Some("iphone") => v.push("--iphone".into()),
                _ => {}
            }
            if let Some(d) = a["device"].as_str() {
                v.extend(["-d".into(), d.into()]);
            }
            if flag("rebuild") == Some(true) {
                v.push("--rebuild".into());
            }
            v
        }
        "chispa_apply" => {
            let mut v = vec!["apply".to_string()];
            if flag("analyze") == Some(false) {
                v.push("--no-analyze".into());
            }
            v
        }
        "chispa_check" => {
            let mut v = vec!["check".to_string()];
            if flag("all") == Some(true) {
                v.push("--all".into());
            }
            if flag("tests") == Some(false) {
                v.push("--no-tests".into());
            }
            if flag("analyze") == Some(false) {
                v.push("--no-analyze".into());
            }
            v
        }
        "chispa_logs" => vec![
            "logs".into(),
            "--since".into(),
            a["since"].as_u64().unwrap_or(0).to_string(),
        ],
        "chispa_status" => vec!["status".into()],
        "chispa_restart" => vec!["restart".into()],
        "chispa_down" => vec!["down".into()],
        _ => return None,
    };
    v.push("--json".into());
    Some(v)
}

fn call(name: &str, a: &Value) -> (String, bool) {
    let Some(args) = args_for(name, a) else {
        return (format!("unknown tool {name}"), true);
    };
    let cwd = a["repo"]
        .as_str()
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let exe = std::env::current_exe().unwrap_or_else(|_| "chispa".into());
    match Command::new(exe).args(&args).current_dir(&cwd).output() {
        Ok(o) => {
            let out = String::from_utf8_lossy(&o.stdout).trim().to_string();
            let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
            let text = if out.is_empty() {
                json!({ "error": err }).to_string()
            } else {
                out
            };
            (text, !o.status.success())
        }
        Err(e) => (json!({ "error": e.to_string() }).to_string(), true),
    }
}

pub fn serve() -> Result<(), String> {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines().map_while(Result::ok) {
        let Ok(m) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let id = m.get("id").cloned();
        let result = match m["method"].as_str().unwrap_or("") {
            "initialize" => json!({
                "protocolVersion": m["params"]["protocolVersion"].as_str().unwrap_or("2025-06-18"),
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "chispa", "version": env!("CARGO_PKG_VERSION") },
                "instructions": "chispa runs and checks a Flutter app for an agent. Typical loop: chispa_up once; edit files; chispa_apply after each batch of edits (it says if the change applied and shows compile errors); chispa_check before finishing; chispa_down at the end.",
            }),
            "tools/list" => json!({ "tools": tools() }),
            "tools/call" => {
                let (text, is_error) = call(
                    m["params"]["name"].as_str().unwrap_or(""),
                    &m["params"]["arguments"],
                );
                json!({ "content": [{ "type": "text", "text": text }], "isError": is_error })
            }
            "ping" => json!({}),
            _ if id.is_none() => continue, // notifications
            other => {
                let err = json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": format!("method not found: {other}") } });
                let _ = writeln!(stdout, "{err}");
                let _ = stdout.flush();
                continue;
            }
        };
        let _ = writeln!(
            stdout,
            "{}",
            json!({ "jsonrpc": "2.0", "id": id, "result": result })
        );
        let _ = stdout.flush();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_arguments_map_to_cli() {
        assert_eq!(
            args_for("chispa_up", &json!({ "platform": "android", "rebuild": true })).unwrap(),
            vec!["up", "--android", "--rebuild", "--json"]
        );
        assert_eq!(
            args_for("chispa_logs", &json!({ "since": 42 })).unwrap(),
            vec!["logs", "--since", "42", "--json"]
        );
        assert_eq!(
            args_for("chispa_check", &json!({ "tests": false })).unwrap(),
            vec!["check", "--no-tests", "--json"]
        );
        assert!(args_for("nope", &json!({})).is_none());
        assert_eq!(tools().as_array().unwrap().len(), 7);
    }
}
