//! Runs only the tests that can see a change.
//!
//! After each run chispa keeps a snapshot of every Dart file's size and mtime, and the test files
//! that failed. Next time, the files that changed since are traced through the import graph to the
//! test files that depend on them; those, plus the ones that failed last time, are run through one
//! generated entry file (`.dart_tool/chispa/affected.dart`), so they compile once.
//! A change to `pubspec.lock`, `pubspec.yaml`, a `flutter_test_config.dart` or any non-Dart file
//! under the test directory reruns everything.

use crate::config::Config;
use crate::imports;
use crate::paths::hex;
use crate::tool;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

pub struct Outcome {
    pub ran_files: usize,
    pub total_files: usize,
    pub passed: usize,
    pub failed: Vec<String>,
    pub skipped: usize,
    pub ok: bool,
    pub secs: f64,
}

fn sig(p: &Path) -> Option<String> {
    let m = fs::metadata(p).ok()?;
    let t = m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(format!("{}:{}", m.len(), t.as_nanos()))
}

/// Inputs that affect every test.
fn global_key(repo: &Path, test_dir: &Path) -> String {
    let mut h = Sha256::new();
    for f in ["pubspec.lock", "pubspec.yaml", ".fvmrc"] {
        h.update(f.as_bytes());
        h.update(sig(&repo.join(f)).unwrap_or_default().as_bytes());
    }
    let mut extra = Vec::new();
    walk_non_dart(test_dir, &mut extra);
    let mut cfgs = Vec::new();
    imports::dart_files(test_dir, &mut cfgs);
    extra.extend(
        cfgs.into_iter()
            .filter(|p| p.ends_with("flutter_test_config.dart")),
    );
    extra.sort();
    for f in extra {
        h.update(f.to_string_lossy().as_bytes());
        h.update(sig(&f).unwrap_or_default().as_bytes());
    }
    hex(&h.finalize())[..16].to_string()
}

fn walk_non_dart(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let name = e.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        if p.is_dir() {
            walk_non_dart(&p, out);
        } else if !name.ends_with(".dart") {
            out.push(p);
        }
    }
}

/// Test files that hold tests, not aggregators that only import other test files.
pub fn leaf_tests(test_dir: &Path) -> Vec<PathBuf> {
    let mut all = Vec::new();
    imports::dart_files(test_dir, &mut all);
    all.into_iter()
        .filter(|p| p.to_string_lossy().ends_with("_test.dart"))
        .filter(|p| {
            let src = fs::read_to_string(p).unwrap_or_default();
            !imports::directives(&src)
                .iter()
                .any(|u| !u.contains(':') && u.ends_with("_test.dart"))
        })
        .collect()
}

/// What a scoped check covers: the files changed since a reference point (the caller's full gate)
/// and test files that must run whatever changed (the ones that were red there). With a scope the
/// saved state is neither read nor written: the caller owns the reference point.
#[derive(Debug)]
pub struct Scope {
    pub changed: Vec<PathBuf>,
    pub extra_tests: Vec<PathBuf>,
}

impl Scope {
    /// Reads two lists of repo-relative paths, one per line. Only existing `.dart` files are
    /// accepted: a deleted file or a non-Dart input (assets, fixtures, pubspec) cannot be traced
    /// through imports, so the caller has to run its full gate instead.
    pub fn from_files(repo: &Path, changed: &Path, extra: Option<&Path>) -> Result<Scope, String> {
        let read = |f: &Path| -> Result<Vec<PathBuf>, String> {
            let text = fs::read_to_string(f).map_err(|e| format!("{}: {e}", f.display()))?;
            let mut out = Vec::new();
            for l in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
                let p = repo.join(l);
                if !l.ends_with(".dart") {
                    return Err(format!("{l}: not a Dart file, a scoped check cannot cover it"));
                }
                if !p.is_file() {
                    return Err(format!("{l}: does not exist, a scoped check cannot trace it"));
                }
                out.push(imports::normalize(&p));
            }
            Ok(out)
        };
        Ok(Scope {
            changed: read(changed)?,
            extra_tests: match extra {
                Some(e) => read(e)?,
                None => Vec::new(),
            },
        })
    }
}

pub fn run_scoped(
    repo: &Path,
    cfg: &Config,
    cache: &Path,
    all: bool,
    scope: Option<&Scope>,
) -> Result<Outcome, String> {
    let t0 = Instant::now();
    let test_dir = repo.join("test");
    // One state per branch: switching back to a branch compares against its own last run, not
    // against whatever branch ran last.
    let branch = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .trim()
                .replace(['/', ' ', '\\'], "_")
        })
        .unwrap_or_else(|| "none".into());
    let state_file = cache.join(format!("tests-state-{branch}.json"));
    let leaves = leaf_tests(&test_dir);
    let mut dirs = vec![repo.join("lib"), test_dir.clone()];
    dirs.extend(local_package_libs(repo));
    let graph = imports::build(repo, &dirs);
    let global = global_key(repo, &test_dir);
    let prev: Value = fs::read(&state_file)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(Value::Null);
    // `size:mtime:hash`; the hash is recomputed only for files whose size or mtime moved.
    let sigs: BTreeMap<String, String> = graph
        .files
        .iter()
        .filter_map(|f| {
            let key = f.to_string_lossy().to_string();
            let s = sig(f)?;
            let old = prev["sigs"][&key].as_str().unwrap_or("");
            let reuse = old
                .rsplit_once(':')
                .filter(|(sm, _)| *sm == s)
                .map(|(_, h)| h.to_string());
            let h = reuse
                .unwrap_or_else(|| hex(&Sha256::digest(fs::read(f).unwrap_or_default()))[..16].to_string());
            Some((key, format!("{s}:{h}")))
        })
        .collect();

    let affected: Vec<PathBuf> = if all {
        leaves.clone()
    } else if let Some(sc) = scope {
        for t in &sc.extra_tests {
            if !leaves.contains(t) {
                return Err(format!("{}: not a test file of this repo", t.display()));
            }
        }
        let deps = graph.dependents(&sc.changed);
        leaves
            .iter()
            .filter(|l| deps.contains(*l) || sc.extra_tests.contains(l))
            .cloned()
            .collect()
    } else if prev["global"].as_str() != Some(&global) {
        leaves.clone()
    } else {
        let old: HashMap<String, String> = prev["sigs"]
            .as_object()
            .map(|o| {
                o.iter()
                    .map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_string()))
                    .collect()
            })
            .unwrap_or_default();
        let changed: Vec<PathBuf> = sigs
            .iter()
            // Changed = size+mtime moved AND contents differ: a checkout that rewrites a file with
            // the same bytes runs nothing.
            .filter(|(k, v)| match old.get(*k) {
                None => true,
                Some(o) if o == *v => false,
                Some(o) => o.rsplit(':').next() != v.rsplit(':').next(),
            })
            .map(|(k, _)| PathBuf::from(k))
            .collect();
        if std::env::var_os("CHISPA_DEBUG").is_some() {
            eprintln!("[debug] {} changed file(s):", changed.len());
            for c in changed.iter().take(10) {
                eprintln!("[debug]   {}", c.display());
            }
        }
        let deps = graph.dependents(&changed);
        let failing: BTreeSet<String> = prev["failing"]
            .as_array()
            .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
            .unwrap_or_default();
        leaves
            .iter()
            .filter(|l| deps.contains(*l) || failing.contains(&l.to_string_lossy().to_string()))
            .cloned()
            .collect()
    };
    crate::say!(
        "🧪 tests: {} of {} test files affected{}",
        affected.len(),
        leaves.len(),
        if affected.len() == leaves.len() {
            " (full run)"
        } else {
            ""
        }
    );
    if affected.is_empty() {
        if scope.is_none() {
            save_state(&state_file, &global, &sigs, &[]);
        }
        return Ok(Outcome {
            ran_files: 0,
            total_files: leaves.len(),
            passed: 0,
            failed: vec![],
            skipped: 0,
            ok: true,
            secs: t0.elapsed().as_secs_f64(),
        });
    }

    if affected.len() == leaves.len()
        && let Some(cmd) = cfg.test_full_command.as_deref().filter(|c| !c.trim().is_empty())
    {
        crate::say!("   every test is affected: running `{cmd}`");
        let ok = std::process::Command::new("sh")
            .args(["-c", cmd])
            .current_dir(repo)
            .status()
            .is_ok_and(|s| s.success());
        let failing: Vec<String> = if ok {
            vec![]
        } else {
            leaves.iter().map(|l| l.display().to_string()).collect()
        };
        if scope.is_none() {
            save_state(&state_file, &global, &sigs, &failing);
        }
        return Ok(Outcome {
            ran_files: leaves.len(),
            total_files: leaves.len(),
            passed: 0,
            failed: if ok {
                vec![]
            } else {
                vec![format!("`{cmd}` failed: see its output above")]
            },
            skipped: 0,
            ok,
            secs: t0.elapsed().as_secs_f64(),
        });
    }

    let rels: Vec<String> = affected
        .iter()
        .map(|p| p.strip_prefix(repo).unwrap_or(p).to_string_lossy().to_string())
        .collect();
    // The entry lives in `.dart_tool/chispa/` and is overwritten, never deleted: deleting a Dart
    // file makes a running analysis server re-analyze for ~30 s on a large app; overwriting one
    // outside the analyzed dirs costs nothing.
    let entry_dir = repo.join(".dart_tool/chispa");
    fs::create_dir_all(&entry_dir).map_err(|e| e.to_string())?;
    let _ = fs::remove_dir_all(test_dir.join(".chispa")); // left by chispa 0.1.4
    let entry = entry_dir.join("affected.dart");
    // Flutter applies the nearest `flutter_test_config.dart` to the entry file; the entry is not
    // under the test dir, so it applies the test dir's own config itself.
    let config = test_dir.join("flutter_test_config.dart").is_file();
    let mut src = String::from(
        "// Generated by chispa: the tests affected by the latest changes, overwritten on each run.\n// ignore_for_file: directives_ordering, library_prefixes\nimport 'package:flutter_test/flutter_test.dart';\n",
    );
    if config {
        src.push_str("import '../../test/flutter_test_config.dart' as chispa_config;\n");
    }
    for (i, r) in rels.iter().enumerate() {
        src.push_str(&format!("import '../../{r}' as t{i};\n"));
    }
    src.push_str(if config {
        "\nFuture<void> main() => chispa_config.testExecutable(_tests);\n\nvoid _tests() {\n"
    } else {
        "\nvoid main() {\n"
    });
    for (i, r) in rels.iter().enumerate() {
        src.push_str(&format!("  group('{r}', t{i}.main);\n"));
    }
    src.push_str("}\n");
    fs::write(&entry, src).map_err(|e| e.to_string())?;

    let shards = if affected.len() >= 150 && !home_flutter_settings() {
        cfg.test_shards.unwrap_or(1).max(1)
    } else {
        1
    };
    let (per_file, compiled_all) = run_shards(repo, cfg, cache, &entry, shards)?;

    let mut failed = Vec::new();
    let (mut passed, mut skipped) = (0, 0);
    let mut failing_files = Vec::new();
    let compile_failed = per_file.contains_key("<compile>");
    if let Some(c) = per_file.get("<compile>") {
        failed.extend(c.failures.iter().cloned());
    }
    for r in &rels {
        let st = per_file.get(r);
        // A file with no reported tests counts as green only if every shard compiled and finished.
        let file_failed = compile_failed || st.map_or(!compiled_all, |s| s.failed > 0);
        if let Some(s) = st {
            passed += s.passed;
            skipped += s.skipped;
            failed.extend(s.failures.iter().cloned());
        }
        if file_failed {
            failing_files.push(format!("{}", repo.join(r).display()));
        }
    }
    if scope.is_none() {
        save_state(&state_file, &global, &sigs, &failing_files);
    }
    Ok(Outcome {
        ran_files: affected.len(),
        total_files: leaves.len(),
        passed,
        ok: failing_files.is_empty(),
        failed,
        skipped,
        secs: t0.elapsed().as_secs_f64(),
    })
}

fn local_package_libs(repo: &Path) -> Vec<PathBuf> {
    let cfg = repo.join(".dart_tool/package_config.json");
    let Some(v) = fs::read(&cfg)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
    else {
        return vec![];
    };
    v["packages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| {
            let root = p["rootUri"].as_str()?;
            (!root.starts_with("file:"))
                .then(|| imports::normalize(&repo.join(".dart_tool").join(root).join("lib")))
        })
        .filter(|d| d.starts_with(repo) && d != &repo.join("lib"))
        .collect()
}

fn save_state(file: &Path, global: &str, sigs: &BTreeMap<String, String>, failing: &[String]) {
    let v = json!({ "global": global, "sigs": sigs, "failing": failing });
    let _ = fs::write(file, v.to_string());
}

fn home_flutter_settings() -> bool {
    std::env::var("HOME").is_ok_and(|h| Path::new(&h).join(".flutter_settings").is_file())
}

#[derive(Default)]
struct FileStats {
    passed: usize,
    failed: usize,
    skipped: usize,
    failures: Vec<String>,
}

/// Runs the entry file in `shards` processes (each with its own build dir, so native assets don't
/// collide) and collects per-file results from the JSON reporter. Returns them and whether every
/// shard compiled and finished.
fn run_shards(
    repo: &Path,
    cfg: &Config,
    cache: &Path,
    entry: &Path,
    shards: usize,
) -> Result<(HashMap<String, FileStats>, bool), String> {
    let user_settings = std::env::var("XDG_CONFIG_HOME")
        .map(|x| PathBuf::from(x).join("settings"))
        .unwrap_or_else(|_| {
            PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".config/flutter/settings")
        });
    let mut children = Vec::new();
    for i in 0..shards {
        let mut cmd = tool::flutter(repo, cfg);
        cmd.args(["test", &entry.to_string_lossy(), "--no-pub", "--reporter", "json"])
            .current_dir(repo)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if shards > 1 {
            let dir = cache.join(format!("shard{i}"));
            let _ = fs::create_dir_all(&dir);
            let mut s: Value = fs::read(&user_settings)
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or(json!({}));
            s["build-dir"] = json!(format!("build/chispa-shard{i}"));
            let _ = fs::write(dir.join("settings"), s.to_string());
            cmd.env("XDG_CONFIG_HOME", &dir).args([
                "--total-shards",
                &shards.to_string(),
                "--shard-index",
                &i.to_string(),
            ]);
        }
        children.push(cmd.spawn().map_err(|e| format!("flutter test: {e}"))?);
    }
    let shared: std::sync::Arc<std::sync::Mutex<HashMap<String, FileStats>>> = Default::default();
    let done_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut readers = Vec::new();
    for c in &mut children {
        let out = c.stdout.take().unwrap();
        let err = c.stderr.take().unwrap();
        let (shared, done_count) = (shared.clone(), done_count.clone());
        readers.push(std::thread::spawn(move || read_json(out, &shared, &done_count)));
        std::thread::spawn(move || {
            for l in BufReader::new(err).lines().map_while(Result::ok) {
                if !l.trim().is_empty() {
                    eprintln!("   {l}");
                }
            }
        });
    }
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let progress = {
        let (stop, done_count) = (stop.clone(), done_count.clone());
        let t = Instant::now();
        std::thread::spawn(move || {
            let mut next = 15;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(200));
                if t.elapsed().as_secs() >= next {
                    next += 15;
                    let n = done_count.load(std::sync::atomic::Ordering::Relaxed);
                    crate::say!("   … {n} tests done ({:.0} s)", t.elapsed().as_secs_f64());
                }
            }
        })
    };
    let mut all_ok = true;
    for (c, r) in children.iter_mut().zip(readers) {
        let finished = r.join().unwrap_or(false);
        let status = c.wait().map_err(|e| e.to_string())?;
        all_ok &= finished && (status.success() || status.code() == Some(1));
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = progress.join();
    let map = std::mem::take(&mut *shared.lock().unwrap());
    Ok((map, all_ok))
}

/// Reads one shard's JSON reporter. Returns whether it reached `done`.
fn read_json(
    out: impl std::io::Read,
    shared: &std::sync::Mutex<HashMap<String, FileStats>>,
    done_count: &std::sync::atomic::AtomicUsize,
) -> bool {
    let mut names: HashMap<u64, (String, bool)> = HashMap::new();
    let mut errors: HashMap<u64, String> = HashMap::new();
    let mut done = false;
    for l in BufReader::new(out).lines().map_while(Result::ok) {
        let Ok(v) = serde_json::from_str::<Value>(&l) else {
            continue;
        };
        match v["type"].as_str() {
            Some("testStart") => {
                let id = v["test"]["id"].as_u64().unwrap_or(0);
                let name = v["test"]["name"].as_str().unwrap_or("").to_string();
                names.insert(id, (name, false));
            }
            Some("error") => {
                let id = v["testID"].as_u64().unwrap_or(0);
                let e = errors.entry(id).or_default();
                if e.len() < 2000 {
                    e.push_str(v["error"].as_str().unwrap_or(""));
                    e.push('\n');
                }
            }
            Some("testDone") => {
                let id = v["testID"].as_u64().unwrap_or(0);
                let hidden = v["hidden"].as_bool().unwrap_or(false);
                let result = v["result"].as_str().unwrap_or("error");
                let skipped = v["skipped"].as_bool().unwrap_or(false);
                let Some((name, _)) = names.get(&id) else { continue };
                let file = name.split(' ').next().unwrap_or("").to_string();
                let mut map = shared.lock().unwrap();
                if !file.ends_with("_test.dart") {
                    // `loading …`: a compile error fails everything in this shard.
                    if result != "success" {
                        let msg = errors.get(&id).cloned().unwrap_or_default();
                        crate::say!("🔴 {name}\n{}", indent(&msg));
                        let e = map.entry("<compile>".into()).or_default();
                        e.failed += 1;
                        e.failures.push(format!("{name}\n{}", indent(&msg)));
                    }
                    continue;
                }
                let st = map.entry(file).or_default();
                if result == "success" {
                    if skipped {
                        st.skipped += 1;
                    } else if !hidden {
                        st.passed += 1;
                    }
                } else {
                    st.failed += 1;
                    let msg = errors.get(&id).cloned().unwrap_or_default();
                    st.failures.push(format!("{name}\n{}", indent(&msg)));
                }
                if !hidden {
                    done_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            }
            Some("done") => done = true,
            _ => {}
        }
    }
    done
}

fn indent(s: &str) -> String {
    s.lines()
        .take(12)
        .map(|l| format!("      {l}"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregators_are_not_leaves() {
        let d = tempfile::tempdir().unwrap();
        let t = d.path().join("test");
        fs::create_dir_all(t.join("a")).unwrap();
        fs::write(
            t.join("main_test.dart"),
            "import 'a/a_test.dart' as a;\nvoid main() { a.main(); }",
        )
        .unwrap();
        fs::write(
            t.join("a/a_test.dart"),
            "import 'package:flutter_test/flutter_test.dart';\nvoid main() {}",
        )
        .unwrap();
        fs::write(t.join("a/helper.dart"), "").unwrap();
        let leaves = leaf_tests(&t);
        assert_eq!(leaves, vec![t.join("a/a_test.dart")]);
    }

    fn repo_chico() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        fs::create_dir_all(r.join("lib")).unwrap();
        fs::create_dir_all(r.join("test")).unwrap();
        fs::write(r.join("lib/a.dart"), "class A {}").unwrap();
        fs::write(r.join("lib/b.dart"), "class B {}").unwrap();
        fs::write(r.join("assets.json"), "{}").unwrap();
        fs::write(
            r.join("test/a_test.dart"),
            "import 'package:flutter_test/flutter_test.dart';\nimport '../lib/a.dart';\nvoid main() {}",
        )
        .unwrap();
        d
    }

    #[test]
    fn a_scope_only_takes_existing_dart_files() {
        let d = repo_chico();
        let r = d.path();
        let list = r.join("changed.txt");
        fs::write(&list, "lib/a.dart\n\n").unwrap();
        let s = Scope::from_files(r, &list, None).unwrap();
        assert_eq!(s.changed, vec![r.join("lib/a.dart")]);
        fs::write(&list, "assets.json\n").unwrap();
        assert!(
            Scope::from_files(r, &list, None)
                .unwrap_err()
                .contains("not a Dart file")
        );
        fs::write(&list, "lib/gone.dart\n").unwrap();
        assert!(
            Scope::from_files(r, &list, None)
                .unwrap_err()
                .contains("does not exist")
        );
    }

    #[test]
    fn a_scoped_run_with_nothing_affected_runs_nothing_and_keeps_no_state() {
        let d = repo_chico();
        let r = d.path();
        let cache = r.join("cache");
        fs::create_dir_all(&cache).unwrap();
        let scope = Scope {
            changed: vec![r.join("lib/b.dart")],
            extra_tests: vec![],
        };
        let out = run_scoped(r, &Config::default(), &cache, false, Some(&scope)).unwrap();
        assert!(out.ok);
        assert_eq!((out.ran_files, out.total_files), (0, 1));
        assert!(!cache.join("tests-state.json").exists());
    }

    #[test]
    fn a_scoped_run_rejects_an_extra_test_that_is_not_a_leaf() {
        let d = repo_chico();
        let r = d.path();
        let cache = r.join("cache");
        fs::create_dir_all(&cache).unwrap();
        let scope = Scope {
            changed: vec![],
            extra_tests: vec![r.join("lib/a.dart")],
        };
        let e = run_scoped(r, &Config::default(), &cache, false, Some(&scope))
            .err()
            .unwrap();
        assert!(e.contains("not a test file"), "{e}");
    }
}
