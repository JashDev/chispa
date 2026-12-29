//! Control socket: another terminal or an agent drives the running session of a checkout with
//! `chispa reload | restart | status | logs | apply | down`, without touching its terminal.

use crate::apply::{self, Ctx};
use crate::cycles;
use crate::session::Session;
use serde_json::json;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub fn serve(sock: PathBuf, ctx: Arc<Ctx>) -> Result<(), String> {
    if UnixStream::connect(&sock).is_ok() {
        return Err("a chispa session is already running for this checkout".into());
    }
    let _ = std::fs::remove_file(&sock);
    let l = UnixListener::bind(&sock).map_err(|e| format!("socket {}: {e}", sock.display()))?;
    std::thread::spawn(move || {
        for c in l.incoming().flatten() {
            let ctx = ctx.clone();
            std::thread::spawn(move || handle(c, &ctx));
        }
    });
    Ok(())
}

fn handle(c: UnixStream, ctx: &Ctx) {
    let mut line = String::new();
    let _ = BufReader::new(&c).read_line(&mut line);
    let mut parts = line.split_whitespace();
    let s = &ctx.session;
    let r = match parts.next().unwrap_or("") {
        "reload" => step(s, &ctx.cache, false, "requested"),
        "restart" => step(s, &ctx.cache, true, "requested"),
        "status" => {
            let st = s.state.0.lock().unwrap();
            json!({
                "alive": !st.stopped,
                "started": st.started,
                "device": ctx.device,
                "platform": ctx.platform,
                "vm_service": st.ws_uri,
                "uptime_secs": s.t0.elapsed().as_secs(),
                "applies": *ctx.applies.lock().unwrap(),
                "log_cursor": s.log_cursor(),
                "repo": ctx.repo,
            })
            .to_string()
        }
        "logs" => {
            let since: u64 = parts.next().and_then(|n| n.parse().ok()).unwrap_or(0);
            let (lines, next) = s.logs_since(since);
            let lines: Vec<_> = lines
                .into_iter()
                .map(|(id, text)| json!({ "id": id, "text": text }))
                .collect();
            json!({ "next": next, "lines": lines }).to_string()
        }
        "apply" => {
            let analyze = parts.next() != Some("0");
            if !s.state.0.lock().unwrap().started {
                json!({ "applied": false, "error": "the app has not started yet" }).to_string()
            } else {
                apply::apply(ctx, analyze).to_string()
            }
        }
        "stop" => {
            s.stop();
            "stopped".into()
        }
        other => format!("unknown command: {other}"),
    };
    let _ = writeln!(&c, "{r}");
}

/// A reload or restart, recorded. A rejected reload falls back to a restart.
pub fn step(s: &Session, cache: &Path, full: bool, reason: &str) -> String {
    let kind = if full { "restart" } else { "reload" };
    match s.restart(full, reason) {
        Ok(secs) => {
            cycles::record(cache, kind, secs, reason);
            format!("✅ {kind} in {secs:.2} s ({reason})")
        }
        Err(e) if !full => {
            let r = step(s, cache, true, &format!("reload rejected: {e}"));
            format!("⚠️  reload rejected ({e}) → {r}")
        }
        Err(e) => format!("🔴 {kind} failed: {e}"),
    }
}

pub fn send(sock: &Path, cmd: &str) -> Result<String, String> {
    let mut c = UnixStream::connect(sock).map_err(|_| "no chispa session running for this checkout")?;
    writeln!(c, "{cmd}").map_err(|e| e.to_string())?;
    let mut r = String::new();
    BufReader::new(c).read_line(&mut r).map_err(|e| e.to_string())?;
    Ok(r.trim_end().to_string())
}
