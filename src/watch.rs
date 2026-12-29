//! Watches `.dart` files and `HEAD`. On save it picks reload or restart with `classify`; if the file
//! has a `part '….g.dart'` and its package runs a generator, it waits for the regeneration first.
//! On a branch switch it relaunches the generators and restarts the app once they are done.

use crate::classify::{Step, classify};
use crate::control::step;
use crate::generator::Generators;
use crate::session::Session;
use notify::{RecursiveMode, Watcher};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

pub fn watch(
    repo: PathBuf,
    dirs: Vec<PathBuf>,
    cache: PathBuf,
    s: Arc<Session>,
    gens: Option<Arc<Generators>>,
) {
    std::thread::spawn(move || {
        let (tx, rx) = channel();
        let Ok(mut w) = notify::recommended_watcher(tx) else {
            eprintln!("🔴 could not create the file watcher");
            return;
        };
        for d in &dirs {
            let _ = w.watch(d, RecursiveMode::Recursive);
        }
        if repo.join(".git").is_dir() {
            let _ = w.watch(&repo.join(".git"), RecursiveMode::NonRecursive);
        }
        let mut seen: HashMap<PathBuf, String> = HashMap::new();
        let mut head = git(&repo, &["rev-parse", "HEAD"]);
        loop {
            let Ok(first) = rx.recv() else { return };
            let mut changed = BTreeSet::new();
            add(&mut changed, first);
            // Debounce: a save or a generator write several files in a row; a checkout writes
            // hundreds and moves HEAD at the end, so with many files wait longer.
            while let Ok(ev) = rx.recv_timeout(Duration::from_millis(400)) {
                add(&mut changed, ev);
            }
            if changed.len() > 50 {
                while let Ok(ev) = rx.recv_timeout(Duration::from_millis(1500)) {
                    add(&mut changed, ev);
                }
            }
            let now = git(&repo, &["rev-parse", "HEAD"]);
            if now != head {
                branch_switch(
                    &repo,
                    &cache,
                    &s,
                    gens.as_deref(),
                    head.as_deref(),
                    now.as_deref(),
                );
                head = now;
                seen.clear();
                // Whatever arrives meanwhile is the tail of the same checkout.
                while rx.recv_timeout(Duration::from_millis(500)).is_ok() {}
                continue;
            }
            if !s.state.0.lock().unwrap().started {
                continue;
            }
            on_save(&repo, &cache, &s, gens.as_deref(), &changed, &mut seen);
        }
    });
}

fn on_save(
    repo: &Path,
    cache: &Path,
    s: &Session,
    gens: Option<&Generators>,
    changed: &BTreeSet<PathBuf>,
    seen: &mut HashMap<PathBuf, String>,
) {
    let mut decision = Step::Reload;
    let mut real = 0;
    let mut wait_for = Vec::new();
    for p in changed {
        let name = p.to_string_lossy();
        let generated = name.ends_with(".g.dart") || name.ends_with(".freezed.dart");
        let generator = gens.and_then(|g| g.for_file(p));
        // A generator's own output triggers nothing: its build is awaited instead.
        if generated && generator.is_some() {
            continue;
        }
        let Ok(new) = std::fs::read_to_string(p) else {
            continue;
        };
        let old = seen.get(p).cloned().or_else(|| git_head(repo, p));
        if old.as_deref() == Some(new.as_str()) {
            continue;
        }
        real += 1;
        if let Some(g) = generator.filter(|_| new.contains(".g.dart';") || new.contains(".freezed.dart';"))
            && !wait_for.iter().any(|(w, _): &(Arc<_>, u64)| Arc::ptr_eq(w, g))
        {
            wait_for.push((g.clone(), g.builds()));
        }
        let rel = p.strip_prefix(repo).unwrap_or(p).to_string_lossy().to_string();
        if decision == Step::Reload {
            decision = classify(&rel, old.as_deref(), &new);
        }
        seen.insert(p.clone(), new);
    }
    if real == 0 {
        return;
    }
    let t = Instant::now();
    for (g, n) in &wait_for {
        match g.wait(*n, Duration::from_secs(120)) {
            Some(true) => {}
            Some(false) => println!("🧬🔴 generation failed: reloading anyway, see the error above"),
            None => println!("🧬⚠️  generation did not finish in 120 s: reloading anyway"),
        }
    }
    if !wait_for.is_empty() {
        println!("🧬 generated in {:.1} s", t.elapsed().as_secs_f64());
    }
    let r = match decision {
        Step::Reload => step(s, cache, false, &format!("{real} file(s)")),
        Step::Restart(why) => step(s, cache, true, &why),
    };
    println!("{r}");
}

fn add(changed: &mut BTreeSet<PathBuf>, ev: notify::Result<notify::Event>) {
    if let Ok(ev) = ev
        && !matches!(ev.kind, notify::EventKind::Access(_))
    {
        for p in ev.paths {
            if p.extension().is_some_and(|e| e == "dart")
                && !p.components().any(|c| c.as_os_str() == ".dart_tool")
            {
                changed.insert(p);
            }
        }
    }
}

fn branch_switch(
    repo: &Path,
    cache: &Path,
    s: &Session,
    gens: Option<&Generators>,
    from: Option<&str>,
    to: Option<&str>,
) {
    let branch = git(repo, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap_or_default();
    println!("🔀 HEAD moved → {branch}");
    let differs = |paths: &[&str]| -> bool {
        let (Some(from), Some(to)) = (from, to) else {
            return true;
        };
        let mut args = vec!["diff", "--quiet", from, to, "--"];
        args.extend_from_slice(paths);
        !Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(&args)
            .status()
            .is_ok_and(|s| s.success())
    };
    let deps = differs(&["pubspec.lock", "*/pubspec.lock"]);
    if differs(&["ios", "android"]) {
        println!("⚠️  this branch changes native code: `chispa stop` and `chispa run` to rebuild");
    }
    let Some(g) = gens else {
        println!("   no generator: run your code generation, then `chispa restart`");
        return;
    };
    let t = Instant::now();
    match g.relaunch_and_wait(deps, Duration::from_secs(900)) {
        Some(true) => {
            let secs = t.elapsed().as_secs_f64();
            crate::cycles::record(cache, "generate-branch-switch", secs, &branch);
            println!("🧬 branch regenerated in {secs:.1} s");
        }
        Some(false) => println!("🧬🔴 generation failed on the new branch"),
        None => println!("🧬⚠️  generation did not finish in 15 min"),
    }
    if deps {
        println!("⚠️  dependencies changed: if the restart fails, `chispa stop` and `chispa run`");
    }
    println!("{}", step(s, cache, true, &format!("switched to {branch}")));
}

fn git(repo: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git").arg("-C").arg(repo).args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The `HEAD` version: the baseline the first time a file is seen.
fn git_head(repo: &Path, p: &Path) -> Option<String> {
    let rel = p.strip_prefix(repo).ok()?;
    let out = Command::new("git")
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
