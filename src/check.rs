//! `chispa check`: the repo's own guardrails, the warm analyzer and the affected tests, with one
//! summary. A fast loop for development; the repo's full gate stays what it is.

use crate::config::Config;
use crate::{analyzer, cycles, paths, testrun};
use std::path::Path;
use std::process::Command;
use std::time::Instant;

pub struct Options {
    pub all: bool,
    pub tests: bool,
    pub analyze: bool,
    /// A scoped check (`--changed`): an infrastructure failure is an error, not a red row, so the
    /// caller can fall back to its full gate instead of asking someone to fix a non-issue.
    pub scope: Option<testrun::Scope>,
}

pub fn run(repo: &Path, cfg: &Config, o: &Options) -> Result<bool, String> {
    let cache = paths::cache_dir(repo);
    let t0 = Instant::now();
    let mut rows: Vec<(String, bool, String)> = Vec::new();

    // The analyzer comes first: when cold it needs ~1.5 min, so it warms up while the rest runs.
    let warm = if o.analyze {
        Some(analyzer::ensure(repo)?)
    } else {
        None
    };
    if warm == Some(false) {
        println!("🔬 analyzer: starting (the first analysis takes a while; later checks take seconds)");
    }
    let analysis = o.analyze.then(|| {
        let repo = repo.to_path_buf();
        std::thread::spawn(move || {
            let t = Instant::now();
            (analyzer::diagnostics(&repo), t.elapsed().as_secs_f64())
        })
    });

    for c in &cfg.check_commands {
        let t = Instant::now();
        let out = Command::new("sh")
            .args(["-c", c])
            .current_dir(repo)
            .output()
            .map_err(|e| e.to_string())?;
        let ok = out.status.success();
        if !ok {
            println!("🔴 {c}");
            print!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
        rows.push((c.clone(), ok, format!("{:.1} s", t.elapsed().as_secs_f64())));
    }

    if o.tests {
        let r = testrun::run_scoped(repo, cfg, &cache, o.all, o.scope.as_ref())?;
        for f in &r.failed {
            println!("🔴 {f}");
        }
        cycles::record(
            &cache,
            "check-tests",
            r.secs,
            &format!("{}/{} files", r.ran_files, r.total_files),
        );
        let detail = if r.ran_files == r.total_files && r.passed == 0 && cfg.test_full_command.is_some() {
            format!(
                "all {} files via `{}` · {:.1} s",
                r.total_files,
                cfg.test_full_command.as_deref().unwrap_or(""),
                r.secs
            )
        } else if r.ran_files == 0 {
            format!("nothing changed since the last green run · {:.1} s", r.secs)
        } else {
            format!(
                "{} files of {} · {} passed{}{} · {:.1} s",
                r.ran_files,
                r.total_files,
                r.passed,
                if r.failed.is_empty() {
                    String::new()
                } else {
                    format!(" · {} failed", r.failed.len())
                },
                if r.skipped > 0 {
                    format!(" · {} skipped", r.skipped)
                } else {
                    String::new()
                },
                r.secs
            )
        };
        rows.push(("tests".into(), r.ok, detail));
    }

    if let Some(h) = analysis {
        let (res, secs) = h.join().map_err(|_| "analyzer thread panicked")?;
        let dirs: Vec<String> = cfg
            .analyze_dirs()
            .iter()
            .map(|d| format!("{}/{d}/", repo.display()))
            .collect();
        let fatal = cfg.fatal_severity();
        match res {
            Ok(diags) => {
                let mut shown: Vec<_> = diags
                    .into_iter()
                    .filter(|d| dirs.iter().any(|p| d.path.starts_with(p.as_str())) && d.severity <= 3)
                    .collect();
                shown.sort_by(|a, b| (a.severity, &a.path, a.line).cmp(&(b.severity, &b.path, b.line)));
                let failing = shown.iter().filter(|d| d.severity <= fatal).count();
                for d in &shown {
                    let rel = d
                        .path
                        .strip_prefix(&format!("{}/", repo.display()))
                        .unwrap_or(&d.path)
                        .to_string();
                    let sev = ["", "error", "warning", "info"][d.severity as usize];
                    println!(
                        "   {sev} • {rel}:{}:{} • {} • {}",
                        d.line, d.col, d.message, d.code
                    );
                }
                cycles::record(&cache, "check-analyze", secs, &format!("{} issues", shown.len()));
                rows.push((
                    "analyze".into(),
                    failing == 0,
                    format!(
                        "{} issue(s){} · {:.1} s",
                        shown.len(),
                        if warm == Some(true) {
                            " · warm"
                        } else {
                            " · cold start"
                        },
                        secs
                    ),
                ));
            }
            Err(e) if o.scope.is_some() => return Err(format!("analyzer: {e}")),
            Err(e) => rows.push(("analyze".into(), false, e)),
        }
    }

    let ok = rows.iter().all(|r| r.1);
    println!("\n  chispa check · {:.1} s", t0.elapsed().as_secs_f64());
    for (name, pass, detail) in &rows {
        println!("  {} {name:<16} {detail}", if *pass { "✅" } else { "❌" });
    }
    cycles::record(
        &cache,
        "check",
        t0.elapsed().as_secs_f64(),
        if ok { "ok" } else { "failed" },
    );
    Ok(ok)
}
