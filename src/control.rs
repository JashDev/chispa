//! Control socket: another terminal (or an agent) asks for `reload`, `restart`, `status` or `stop`
//! with `chispa <command>`, without touching the session's terminal.

use crate::cycles;
use crate::session::Session;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub fn serve(sock: PathBuf, cache: PathBuf, s: Arc<Session>) -> Result<(), String> {
    if UnixStream::connect(&sock).is_ok() {
        return Err("a chispa session is already running for this checkout".into());
    }
    let _ = std::fs::remove_file(&sock);
    let l = UnixListener::bind(&sock).map_err(|e| format!("socket {}: {e}", sock.display()))?;
    std::thread::spawn(move || {
        for c in l.incoming().flatten() {
            let (s, cache) = (s.clone(), cache.clone());
            std::thread::spawn(move || handle(c, &s, &cache));
        }
    });
    Ok(())
}

fn handle(c: UnixStream, s: &Session, cache: &Path) {
    let mut line = String::new();
    let _ = BufReader::new(&c).read_line(&mut line);
    let r = match line.trim() {
        "reload" => step(s, cache, false, "requested"),
        "restart" => step(s, cache, true, "requested"),
        "status" => {
            let st = s.state.0.lock().unwrap();
            format!(
                "alive: {} · started: {} · vm: {} · {:.0} s",
                !st.stopped,
                st.started,
                st.ws_uri.as_deref().unwrap_or("-"),
                s.t0.elapsed().as_secs_f64()
            )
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
