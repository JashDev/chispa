//! `chispa apply`: the agent's "my edits are done, put them in the app". An agent edits a batch of
//! files and then asks once, instead of a reload per save. chispa finds what changed since the last
//! apply (or the launch), waits for `build_runner` when a changed file has generated parts, picks
//! hot reload or restart, and answers with one JSON object: whether it applied, the compile errors
//! the app logged, and the analyzer's diagnostics for the changed files when the analyzer is warm.

use crate::classify::{Step, classify};
use crate::config::Config;
use crate::generator::Generators;
use crate::session::Session;
use crate::{analyzer, cycles, fingerprint};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

/// What a running session remembers between applies.
pub struct Ctx {
    pub repo: PathBuf,
    pub cache: PathBuf,
    pub cfg: Config,
    pub device: String,
    pub platform: String,
    pub session: Arc<Session>,
    pub gens: Option<Arc<Generators>>,
    /// `path → size:mtime:hash` at the last apply (or launch).
    pub snapshot: Mutex<BTreeMap<PathBuf, String>>,
    /// Contents of files as last applied: the baseline to classify the next change of each.
    pub seen: Mutex<HashMap<PathBuf, String>>,
    pub applies: Mutex<u64>,
}

fn sig(p: &Path) -> Option<String> {
    let m = std::fs::metadata(p).ok()?;
    let t = m.modified().ok()?.duration_since(SystemTime::UNIX_EPOCH).ok()?;
    Some(format!("{}:{}", m.len(), t.as_nanos()))
}

/// `size:mtime:hash` of every Dart file under the watched dirs, hashing only what moved.
pub fn snapshot(cfg: &Config, repo: &Path, prev: &BTreeMap<PathBuf, String>) -> BTreeMap<PathBuf, String> {
    let mut files = Vec::new();
    for d in cfg.watch_dirs(repo) {
        fingerprint::walk_dart(&d, &mut files);
    }
    files
        .into_iter()
        .filter_map(|f| {
            let s = sig(&f)?;
            let old = prev.get(&f).map(String::as_str).unwrap_or("");
            let h = old
                .rsplit_once(':')
                .filter(|(sm, _)| *sm == s)
                .map(|(_, h)| h.to_string())
                .unwrap_or_else(|| {
                    crate::paths::hex(&Sha256::digest(std::fs::read(&f).unwrap_or_default()))[..16]
                        .to_string()
                });
            Some((f, format!("{s}:{h}")))
        })
        .collect()
}

fn hash_of(v: &str) -> &str {
    v.rsplit(':').next().unwrap_or("")
}

pub fn apply(ctx: &Ctx, analyze: bool) -> Value {
    let t0 = Instant::now();
    let cursor = ctx.session.log_cursor();
    let prev = ctx.snapshot.lock().unwrap().clone();
    let now = snapshot(&ctx.cfg, &ctx.repo, &prev);
    let mut changed: Vec<PathBuf> = now
        .iter()
        .filter(|(p, v)| prev.get(*p).is_none_or(|o| hash_of(o) != hash_of(v)))
        .map(|(p, _)| p.clone())
        .collect();
    let removed: Vec<PathBuf> = prev.keys().filter(|p| !now.contains_key(*p)).cloned().collect();
    let rel = |p: &Path| {
        p.strip_prefix(&ctx.repo)
            .unwrap_or(p)
            .to_string_lossy()
            .to_string()
    };
    if changed.is_empty() && removed.is_empty() {
        return json!({ "applied": false, "reason": "no Dart changes since the last apply", "files": [] });
    }
    // Generated files follow their source: they are not the agent's change.
    let generated = |p: &Path| {
        let n = p.to_string_lossy();
        n.ends_with(".g.dart") || n.ends_with(".freezed.dart")
    };
    let sources: Vec<PathBuf> = changed.iter().filter(|p| !generated(p)).cloned().collect();

    // Wait for build_runner when a changed source has generated parts.
    let mut gen_wait = None;
    let mut gen_ok = true;
    if let Some(gens) = &ctx.gens {
        let t = Instant::now();
        let mut waited = false;
        for g in &gens.0 {
            let mine: Vec<&PathBuf> = sources
                .iter()
                .filter(|p| gens.for_file(p).is_some_and(|x| Arc::ptr_eq(x, g)))
                .filter(|p| {
                    std::fs::read_to_string(p)
                        .is_ok_and(|s| s.contains(".g.dart';") || s.contains(".freezed.dart';"))
                })
                .collect();
            let Some(latest) = mine
                .iter()
                .filter_map(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok())
                .max()
            else {
                continue;
            };
            waited = true;
            match g.wait_covering(latest, Duration::from_secs(180)) {
                Some(ok) => gen_ok &= ok,
                None => gen_ok = false,
            }
        }
        if waited {
            gen_wait = Some((t.elapsed().as_secs_f64() * 10.0).round() / 10.0);
            // The generated outputs just changed too: take them into this apply.
            let after = snapshot(&ctx.cfg, &ctx.repo, &now);
            for (p, v) in &after {
                if now.get(p).is_none_or(|o| hash_of(o) != hash_of(v)) && !changed.contains(p) {
                    changed.push(p.clone());
                }
            }
            *ctx.snapshot.lock().unwrap() = after;
        }
    }

    // Reload or restart.
    let mut decision = Step::Reload;
    {
        let seen = ctx.seen.lock().unwrap();
        for p in &sources {
            let new = std::fs::read_to_string(p).unwrap_or_default();
            let old = seen.get(p).cloned().or_else(|| git_head(&ctx.repo, p));
            if let Step::Restart(why) = classify(&rel(p), old.as_deref(), &new) {
                decision = Step::Restart(why);
                break;
            }
        }
    }
    if !removed.is_empty() && decision == Step::Reload {
        decision = Step::Restart("a Dart file was removed".into());
    }
    let (full, reason) = match &decision {
        Step::Reload => (false, format!("{} file(s)", sources.len().max(changed.len()))),
        Step::Restart(why) => (true, why.clone()),
    };
    let mut result = ctx.session.restart(full, &reason);
    let mut step = if full { "restart" } else { "reload" };
    if result.is_err() && !full {
        // A rejected reload (a change it cannot apply) gets a restart.
        result = ctx.session.restart(true, "reload rejected");
        step = "restart";
    }
    let (applied, secs, error) = match &result {
        Ok(s) => (true, Some((s * 100.0).round() / 100.0), None),
        Err(e) => (false, None, Some(e.clone())),
    };
    if let Some(s) = secs {
        cycles::record(&ctx.cache, step, s, "apply");
    }
    ctx.session.emit(&format!(
        "{} apply: {step} ({reason}){}",
        if applied { "✅" } else { "🔴" },
        error.as_deref().map(|e| format!(": {e}")).unwrap_or_default()
    ));

    // Compile errors the app or the tool logged during the apply.
    let (lines, _) = ctx.session.logs_since(cursor);
    let errors: Vec<&String> = lines
        .iter()
        .map(|(_, l)| l)
        .filter(|l| l.contains("Error:") || l.contains("error:") || l.contains("Exception"))
        .take(30)
        .collect();

    // Remember what was applied.
    {
        let mut seen = ctx.seen.lock().unwrap();
        for p in &sources {
            if let Ok(c) = std::fs::read_to_string(p) {
                seen.insert(p.clone(), c);
            }
        }
        let mut snap = ctx.snapshot.lock().unwrap();
        if gen_wait.is_none() {
            *snap = now;
        }
    }
    *ctx.applies.lock().unwrap() += 1;

    // Diagnostics of the changed files, when the analyzer is already warm (or asked for).
    let mut diagnostics = Vec::new();
    let mut project_errors = Value::Null;
    if analyze
        && std::os::unix::net::UnixStream::connect(analyzer::socket(&ctx.repo)).is_ok()
        && let Ok(ds) = analyzer::diagnostics(&ctx.repo)
    {
        {
            let files: Vec<String> = changed.iter().map(|p| p.to_string_lossy().to_string()).collect();
            project_errors = json!(ds.iter().filter(|d| d.severity == 1).count());
            for d in ds.iter().filter(|d| files.contains(&d.path) && d.severity <= 3) {
                let sev = ["", "error", "warning", "info"][d.severity as usize];
                diagnostics.push(json!({
                    "severity": sev,
                    "file": rel(Path::new(&d.path)), "line": d.line, "col": d.col,
                    "message": d.message, "code": d.code,
                }));
            }
        }
    }

    json!({
        "applied": applied,
        "step": step,
        "reason": reason,
        "secs": secs,
        "error": error,
        "files": sources.iter().map(|p| rel(p)).collect::<Vec<_>>(),
        "removed": removed.iter().map(|p| rel(p)).collect::<Vec<_>>(),
        "generator": gen_wait.map(|s| json!({ "waited_secs": s, "ok": gen_ok })),
        "app_errors": errors,
        "diagnostics": diagnostics,
        "project_errors": project_errors,
        "total_secs": (t0.elapsed().as_secs_f64() * 10.0).round() / 10.0,
    })
}

fn git_head(repo: &Path, p: &Path) -> Option<String> {
    let rel = p.strip_prefix(repo).ok()?;
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .arg("show")
        .arg(format!("HEAD:{}", rel.to_string_lossy()))
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}
