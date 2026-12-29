//! One `flutter run --machine` session: launched once and driven over JSON-RPC (stdin/stdout).
//! Reload and restart are `app.restart` requests; the response says whether it applied.

use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct State {
    pub app_id: Option<String>,
    pub ws_uri: Option<String>,
    pub started: bool,
    pub stopped: bool,
    pending: HashMap<u64, Sender<Value>>,
}

/// The last lines of the session (app logs, progress, chispa's own events), each with an
/// increasing id, so an agent reads only what is new (`chispa logs --since <id>`).
#[derive(Default)]
pub struct Logs {
    next: u64,
    lines: std::collections::VecDeque<(u64, String)>,
}

const LOG_KEEP: usize = 5000;

pub struct Session {
    pub logs: Mutex<Logs>,
    stdin: Mutex<ChildStdin>,
    child: Mutex<Child>,
    pub state: Arc<(Mutex<State>, Condvar)>,
    next_id: AtomicU64,
    pub t0: Instant,
}

impl Session {
    /// `cmd` is the flutter command (`flutter` or `fvm flutter`); `--machine -d <device>` is added.
    pub fn spawn(mut cmd: Command, device: &str, args: &[String]) -> Result<Arc<Self>, String> {
        let mut child = cmd
            .args(["run", "--machine", "-d", device])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Its own process group: the terminal's Ctrl-C reaches only chispa, which then stops
            // flutter cleanly and kills the workers it leaves behind.
            .process_group(0)
            .spawn()
            .map_err(|e| format!("could not launch flutter run: {e}"))?;
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let s = Arc::new(Session {
            logs: Mutex::new(Logs::default()),
            stdin: Mutex::new(child.stdin.take().unwrap()),
            child: Mutex::new(child),
            state: Arc::new((Mutex::new(State::default()), Condvar::new())),
            next_id: AtomicU64::new(1),
            t0: Instant::now(),
        });
        let s2 = s.clone();
        std::thread::spawn(move || s2.read(BufReader::new(stdout)));
        // flutter's stderr carries compile errors of a reload: into the log, where `apply` finds them.
        let s3 = s.clone();
        std::thread::spawn(move || {
            for l in BufReader::new(stderr).lines().map_while(Result::ok) {
                if !l.trim().is_empty() {
                    s3.emit(&l);
                }
            }
        });
        Ok(s)
    }

    fn read(&self, out: impl BufRead) {
        let (lock, cv) = &*self.state;
        for line in out.lines().map_while(Result::ok) {
            let Some(msgs) = line
                .starts_with('[')
                .then(|| serde_json::from_str::<Vec<Value>>(&line).ok())
                .flatten()
            else {
                if !line.trim().is_empty() {
                    self.emit(&line);
                }
                continue;
            };
            let t = self.t0.elapsed().as_secs_f64();
            for m in msgs {
                let mut st = lock.lock().unwrap();
                if let Some(id) = m.get("id").and_then(Value::as_u64) {
                    if let Some(tx) = st.pending.remove(&id) {
                        let _ = tx.send(m);
                    }
                    continue;
                }
                let p = &m["params"];
                match m["event"].as_str().unwrap_or("") {
                    "app.start" => st.app_id = p["appId"].as_str().map(String::from),
                    "app.debugPort" => st.ws_uri = p["wsUri"].as_str().map(String::from),
                    "app.started" => {
                        st.started = true;
                        cv.notify_all();
                    }
                    "app.stop" => {
                        st.stopped = true;
                        cv.notify_all();
                    }
                    "app.progress" => {
                        if let Some(msg) = p["message"].as_str().filter(|m| !m.starts_with("Syncing")) {
                            self.emit(&format!("⏱  {t:6.1}s  {msg}"));
                        }
                    }
                    "app.log" => {
                        drop(st);
                        self.emit(p["log"].as_str().unwrap_or(""));
                    }
                    _ => {}
                }
            }
        }
        let mut st = lock.lock().unwrap();
        st.stopped = true;
        cv.notify_all();
    }

    /// Prints a line and keeps it in the log buffer.
    pub fn emit(&self, line: &str) {
        println!("{line}");
        let mut l = self.logs.lock().unwrap();
        let id = l.next;
        l.next += 1;
        l.lines.push_back((id, line.to_string()));
        if l.lines.len() > LOG_KEEP {
            l.lines.pop_front();
        }
    }

    /// The next id to be assigned: a cursor for "everything after now".
    pub fn log_cursor(&self) -> u64 {
        self.logs.lock().unwrap().next
    }

    /// Lines with id >= `since`, and the next cursor.
    pub fn logs_since(&self, since: u64) -> (Vec<(u64, String)>, u64) {
        let l = self.logs.lock().unwrap();
        (
            l.lines.iter().filter(|(i, _)| *i >= since).cloned().collect(),
            l.next,
        )
    }

    /// Waits for `app.started` (true) or for the process to die (false).
    pub fn wait_started(&self, timeout: Duration) -> bool {
        let (lock, cv) = &*self.state;
        let st = lock.lock().unwrap();
        let (st, _) = cv
            .wait_timeout_while(st, timeout, |s| !s.started && !s.stopped)
            .unwrap();
        st.started
    }

    /// Waits until the app ends (`stop`, Ctrl-C, or it was closed).
    pub fn wait_stopped(&self) {
        let (lock, cv) = &*self.state;
        let st = lock.lock().unwrap();
        drop(cv.wait_while(st, |s| !s.stopped).unwrap());
    }

    fn rpc(&self, method: &str, params: Value) -> Result<Value, String> {
        self.rpc_within(method, params, Duration::from_secs(180))
    }

    fn rpc_within(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = channel();
        self.state.0.lock().unwrap().pending.insert(id, tx);
        let msg = json!([{ "id": id, "method": method, "params": params }]);
        {
            let mut w = self.stdin.lock().unwrap();
            writeln!(w, "{msg}")
                .and_then(|_| w.flush())
                .map_err(|e| e.to_string())?;
        }
        rx.recv_timeout(timeout)
            .map_err(|_| format!("{method}: no answer in {} s", timeout.as_secs()))
    }

    /// Hot reload (`full = false`) or restart (`true`). Returns the seconds it took.
    pub fn restart(&self, full: bool, reason: &str) -> Result<f64, String> {
        let app_id = self
            .state
            .0
            .lock()
            .unwrap()
            .app_id
            .clone()
            .ok_or("the app has not started yet")?;
        let t = Instant::now();
        let r = self.rpc(
            "app.restart",
            json!({ "appId": app_id, "fullRestart": full, "pause": false, "reason": reason }),
        )?;
        let secs = t.elapsed().as_secs_f64();
        if let Some(e) = r.get("error") {
            return Err(e.to_string());
        }
        match r["result"]["code"].as_i64() {
            Some(0) | None => Ok(secs),
            _ => Err(r["result"]["message"].as_str().unwrap_or("rejected").to_string()),
        }
    }

    /// Asks flutter to stop the app (3 s at most: flutter may already be gone), then kills its
    /// whole process group. Never blocks for more than a few seconds.
    pub fn stop(&self) {
        let (app_id, alive) = {
            let st = self.state.0.lock().unwrap();
            (st.app_id.clone(), !st.stopped)
        };
        if let (Some(app_id), true) = (app_id, alive) {
            let _ = self.rpc_within("app.stop", json!({ "appId": app_id }), Duration::from_secs(3));
        }
        crate::paths::kill_group(&mut self.child.lock().unwrap(), Duration::from_secs(3));
        let (lock, cv) = &*self.state;
        lock.lock().unwrap().stopped = true;
        cv.notify_all();
    }
}
