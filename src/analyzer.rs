//! A warm analyzer: a background `chispa analyzer-daemon` keeps `dart language-server` (the same
//! analysis server an IDE uses) alive for the checkout and answers over a Unix socket. The server
//! watches the files itself, so after an edit only what changed is re-analyzed: on a 14,000-file
//! app the whole project is up to date ~1.5 s after a save, where `dart analyze` starts from zero
//! (~100 s). The daemon exits after 3 idle hours or on `chispa check --stop`.

use crate::config::Config;
use crate::{paths, tool};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const IDLE_EXIT: Duration = Duration::from_secs(3 * 3600);

#[derive(Default)]
struct State {
    diagnostics: HashMap<String, Vec<Value>>,
    initialized: bool,
    seen_analyzing: bool,
    analyzing: bool,
    /// When the analyzing flag last changed: «idle» only counts once it has been stable a moment.
    changed: Option<Instant>,
}

pub fn socket(repo: &Path) -> PathBuf {
    paths::cache_dir(repo).join("analyzer.sock")
}

/// One diagnostic, as `chispa check` prints it.
pub struct Diagnostic {
    pub path: String,
    pub line: u64,
    pub col: u64,
    /// 1 error, 2 warning, 3 info, 4 hint (LSP).
    pub severity: u64,
    pub code: String,
    pub message: String,
}

// ---------- client ----------

/// Connects to the daemon, starting it if needed. Returns whether it was already warm.
pub fn ensure(repo: &Path) -> Result<bool, String> {
    let sock = socket(repo);
    if UnixStream::connect(&sock).is_ok() {
        return Ok(true);
    }
    let _ = std::fs::remove_file(&sock);
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let log =
        std::fs::File::create(paths::cache_dir(repo).join("analyzer.log")).map_err(|e| e.to_string())?;
    std::process::Command::new(exe)
        .arg("analyzer-daemon")
        .current_dir(repo)
        .stdin(Stdio::null())
        .stdout(log.try_clone().map_err(|e| e.to_string())?)
        .stderr(log)
        .process_group(0)
        .spawn()
        .map_err(|e| format!("could not start the analyzer daemon: {e}"))?;
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(30) {
        if UnixStream::connect(&sock).is_ok() {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err("the analyzer daemon did not come up (see analyzer.log in chispa's cache)".into())
}

fn request(repo: &Path, cmd: &str) -> Result<Vec<String>, String> {
    let mut c = UnixStream::connect(socket(repo)).map_err(|_| "the analyzer daemon is not running")?;
    writeln!(c, "{cmd}").map_err(|e| e.to_string())?;
    let mut lines = Vec::new();
    for l in BufReader::new(c).lines().map_while(Result::ok) {
        if l == "END" {
            return Ok(lines);
        }
        lines.push(l);
    }
    Err("the analyzer daemon closed the connection".into())
}

/// Every diagnostic of the project once the analysis is up to date.
pub fn diagnostics(repo: &Path) -> Result<Vec<Diagnostic>, String> {
    let lines = request(repo, "diagnostics")?;
    if let Some(e) = lines.first().and_then(|l| l.strip_prefix("ERROR ")) {
        return Err(e.to_string());
    }
    Ok(lines
        .iter()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .map(|v| Diagnostic {
            path: v["path"].as_str().unwrap_or("").to_string(),
            line: v["line"].as_u64().unwrap_or(0),
            col: v["col"].as_u64().unwrap_or(0),
            severity: v["severity"].as_u64().unwrap_or(1),
            code: v["code"].as_str().unwrap_or("").to_string(),
            message: v["message"].as_str().unwrap_or("").to_string(),
        })
        .collect())
}

pub fn stop(repo: &Path) -> bool {
    request(repo, "stop").is_ok()
}

// ---------- daemon ----------

pub fn daemon(repo: &Path, cfg: &Config) -> Result<(), String> {
    let mut child = tool::dart(repo, cfg)
        .args([
            "language-server",
            "--protocol=lsp",
            "--client-id=chispa",
            "--client-version=1",
        ])
        .current_dir(repo)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|e| format!("dart language-server: {e}"))?;
    let stdin = Arc::new(Mutex::new(child.stdin.take().unwrap()));
    let stdout = child.stdout.take().unwrap();
    let state = Arc::new((Mutex::new(State::default()), Condvar::new()));
    {
        let state = state.clone();
        std::thread::spawn(move || read_lsp(stdout, &state));
    }
    let uri = format!(
        "file://{}",
        repo.display().to_string().replace('%', "%25").replace(' ', "%20")
    );
    send(
        &stdin,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "processId": std::process::id(), "rootUri": uri, "capabilities": {},
            "initializationOptions": { "onlyAnalyzeProjectsWithOpenFiles": false }
        }}),
    );
    std::thread::sleep(Duration::from_millis(500));
    send(
        &stdin,
        &json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} }),
    );

    let sock = socket(repo);
    let _ = std::fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock).map_err(|e| e.to_string())?;
    let last = Arc::new(Mutex::new(Instant::now()));
    {
        // Idle exit, and exit if the language server dies.
        let (last, sock) = (last.clone(), sock.clone());
        let pid = child.id();
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(30));
                let alive = std::process::Command::new("kill")
                    .args(["-0", &pid.to_string()])
                    .status()
                    .is_ok_and(|s| s.success());
                if !alive || last.lock().unwrap().elapsed() > IDLE_EXIT {
                    let _ = std::process::Command::new("kill")
                        .args(["-TERM", &format!("-{pid}")])
                        .status();
                    let _ = std::fs::remove_file(&sock);
                    std::process::exit(0);
                }
            }
        });
    }
    let child = Arc::new(Mutex::new(child));
    // One thread per connection: a `diagnostics` request waiting for the analysis never blocks a
    // `status` or `stop`.
    for conn in listener.incoming().flatten() {
        *last.lock().unwrap() = Instant::now();
        let (state, child, sock) = (state.clone(), child.clone(), sock.clone());
        std::thread::spawn(move || handle(conn, &state, &child, &sock));
    }
    Ok(())
}

fn handle(
    conn: UnixStream,
    state: &Arc<(Mutex<State>, Condvar)>,
    child: &Arc<Mutex<std::process::Child>>,
    sock: &Path,
) {
    let mut line = String::new();
    let _ = BufReader::new(&conn).read_line(&mut line);
    let mut w = &conn;
    match line.trim() {
        "diagnostics" => {
            if wait_ready(state, Duration::from_secs(900)) {
                let st = state.0.lock().unwrap();
                for (uri, list) in &st.diagnostics {
                    let path = uri
                        .strip_prefix("file://")
                        .unwrap_or(uri)
                        .replace("%20", " ")
                        .replace("%25", "%");
                    for d in list {
                        let code = match &d["code"] {
                            Value::String(s) => s.clone(),
                            Value::Null => String::new(),
                            other => other.to_string(),
                        };
                        let row = json!({
                            "path": path, "severity": d["severity"].as_u64().unwrap_or(1),
                            "line": d["range"]["start"]["line"].as_u64().unwrap_or(0) + 1,
                            "col": d["range"]["start"]["character"].as_u64().unwrap_or(0) + 1,
                            "code": code, "message": d["message"],
                        });
                        let _ = writeln!(w, "{row}");
                    }
                }
            } else {
                let _ = writeln!(w, "ERROR the analysis did not settle in 15 min");
            }
            let _ = writeln!(w, "END");
        }
        "status" => {
            let st = state.0.lock().unwrap();
            let _ = writeln!(w, "initialized={} analyzing={}", st.initialized, st.analyzing);
            let _ = writeln!(w, "END");
        }
        "stop" => {
            let _ = writeln!(w, "END");
            crate::paths::kill_group(&mut child.lock().unwrap(), Duration::from_secs(3));
            let _ = std::fs::remove_file(sock);
            std::process::exit(0);
        }
        _ => {
            let _ = writeln!(w, "END");
        }
    }
}

/// The analysis is up to date: initial analysis done and not analyzing for a stable moment. A
/// request right after a save waits a little so the server's file watcher sees the change first.
fn wait_ready(state: &Arc<(Mutex<State>, Condvar)>, timeout: Duration) -> bool {
    std::thread::sleep(Duration::from_millis(400));
    let t = Instant::now();
    while t.elapsed() < timeout {
        {
            let st = state.0.lock().unwrap();
            let stable = st
                .changed
                .is_none_or(|c| c.elapsed() > Duration::from_millis(300));
            if st.initialized && !st.analyzing && stable {
                return true;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

fn send(stdin: &Arc<Mutex<ChildStdin>>, msg: &Value) {
    let body = msg.to_string();
    let mut w = stdin.lock().unwrap();
    let _ = write!(w, "Content-Length: {}\r\n\r\n{body}", body.len());
    let _ = w.flush();
}

fn read_lsp(out: impl Read, state: &Arc<(Mutex<State>, Condvar)>) {
    let mut r = BufReader::new(out);
    loop {
        let mut len = 0usize;
        loop {
            let mut h = String::new();
            if r.read_line(&mut h).ok().filter(|n| *n > 0).is_none() {
                return;
            }
            let h = h.trim();
            if h.is_empty() {
                break;
            }
            if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                len = v.trim().parse().unwrap_or(0);
            }
        }
        let mut body = vec![0; len];
        if r.read_exact(&mut body).is_err() {
            return;
        }
        let Ok(m) = serde_json::from_slice::<Value>(&body) else {
            continue;
        };
        let (lock, cv) = &**state;
        let mut st = lock.lock().unwrap();
        match m["method"].as_str() {
            Some("$/analyzerStatus") => {
                let a = m["params"]["isAnalyzing"].as_bool().unwrap_or(false);
                // The first analysis is done once the server went busy and came back.
                if a {
                    st.seen_analyzing = true;
                } else if st.seen_analyzing {
                    st.initialized = true;
                }
                st.analyzing = a;
                st.changed = Some(Instant::now());
                cv.notify_all();
            }
            Some("textDocument/publishDiagnostics") => {
                let uri = m["params"]["uri"].as_str().unwrap_or("").to_string();
                let list = m["params"]["diagnostics"].as_array().cloned().unwrap_or_default();
                if list.is_empty() {
                    st.diagnostics.remove(&uri);
                } else {
                    st.diagnostics.insert(uri, list);
                }
            }
            _ => {}
        }
    }
}
