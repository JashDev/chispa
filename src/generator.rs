//! Hot code generation: chispa's own `build_runner watch` per package, the only owner of each
//! package's `.dart_tool/build`.
//!
//! A watch build after one edit takes seconds where a one-shot `build_runner build` pays its full
//! startup every time. What `watch` does NOT do is react to a `git checkout` (it stays alive and
//! idle), so chispa restarts it when `HEAD` moves.

use crate::config::{Config, Stamp};
use crate::tool;
use std::io::{BufRead, BufReader, Read};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

#[derive(Default)]
pub struct State {
    /// Finished builds since chispa started (each `Built with …` / `Failed to build …`).
    pub builds: u64,
    pub last_ok: bool,
    /// Start time and result of each finished build (start = finish − reported duration).
    pub history: Vec<(SystemTime, bool)>,
}

pub struct Generator {
    pub dir: PathBuf,
    repo: PathBuf,
    cfg: Config,
    stamp: Option<Stamp>,
    child: Mutex<Option<Child>>,
    pub state: Arc<(Mutex<State>, Condvar)>,
}

impl Generator {
    fn start(repo: &Path, dir: PathBuf, cfg: &Config) -> Arc<Self> {
        let g = Arc::new(Generator {
            stamp: if dir == repo {
                cfg.generate_stamp.clone()
            } else {
                None
            },
            dir,
            repo: repo.to_path_buf(),
            cfg: cfg.clone(),
            child: Mutex::new(None),
            state: Arc::new((Mutex::new(State::default()), Condvar::new())),
        });
        g.launch();
        g
    }

    fn label(&self) -> String {
        let rel = self
            .dir
            .strip_prefix(&self.repo)
            .unwrap_or(&self.dir)
            .to_string_lossy()
            .to_string();
        if rel.is_empty() { ".".into() } else { rel }
    }

    fn launch(&self) {
        let mut cmd = tool::dart(&self.repo, &self.cfg);
        cmd.args(["run", "build_runner", "watch"])
            .current_dir(&self.dir)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        let Ok(mut child) = cmd.spawn() else {
            eprintln!("🔴 could not launch build_runner watch in {}", self.label());
            return;
        };
        let outs: Vec<Box<dyn Read + Send>> = [
            child.stdout.take().map(|o| Box::new(o) as Box<dyn Read + Send>),
            child.stderr.take().map(|e| Box::new(e) as Box<dyn Read + Send>),
        ]
        .into_iter()
        .flatten()
        .collect();
        for out in outs {
            let (state, label, stamp, dir) = (
                self.state.clone(),
                self.label(),
                self.stamp.clone(),
                self.dir.clone(),
            );
            std::thread::spawn(move || read(BufReader::new(out), &state, &label, stamp.as_ref(), &dir));
        }
        *self.child.lock().unwrap() = Some(child);
        println!("🧬 build_runner watch started in {}", self.label());
    }

    pub fn builds(&self) -> u64 {
        self.state.0.lock().unwrap().builds
    }

    /// Waits for a build finished after `after`. Returns whether it succeeded.
    pub fn wait(&self, after: u64, timeout: Duration) -> Option<bool> {
        let (lock, cv) = &*self.state;
        let st = lock.lock().unwrap();
        let (st, t) = cv.wait_timeout_while(st, timeout, |s| s.builds <= after).unwrap();
        (!t.timed_out()).then_some(st.last_ok)
    }

    /// Waits for a build that started at or after `since` (it saw the change). Returns its result,
    /// or None on timeout.
    pub fn wait_covering(&self, since: SystemTime, timeout: Duration) -> Option<bool> {
        let t = Instant::now();
        loop {
            if let Some(&(_, ok)) = self
                .state
                .0
                .lock()
                .unwrap()
                .history
                .iter()
                .rev()
                .find(|(start, _)| *start >= since)
            {
                return Some(ok);
            }
            if t.elapsed() > timeout {
                return None;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Stops the watch and its whole process tree.
    pub fn stop(&self) {
        if let Some(mut c) = self.child.lock().unwrap().take() {
            crate::paths::kill_group(&mut c, Duration::from_secs(3));
        }
    }

    /// After a branch switch: `pub get` and `build_runner clean` when dependencies changed (outputs
    /// from another generator version are not detected by build_runner), then watch again.
    fn relaunch(&self, deps_changed: bool) {
        self.stop();
        if deps_changed {
            println!(
                "📦 {}: dependencies changed: pub get + build_runner clean",
                self.label()
            );
            let _ = tool::flutter(&self.repo, &self.cfg)
                .args(["pub", "get"])
                .current_dir(&self.dir)
                .status();
            let _ = tool::dart(&self.repo, &self.cfg)
                .args(["run", "build_runner", "clean"])
                .current_dir(&self.dir)
                .status();
        }
        self.launch();
    }
}

impl Drop for Generator {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Every generator of the project.
pub struct Generators(pub Vec<Arc<Generator>>);

impl Generators {
    pub fn start(repo: &Path, cfg: &Config) -> Option<Arc<Self>> {
        if !cfg.generator_enabled(repo) {
            return None;
        }
        let gens: Vec<_> = cfg
            .generator_dirs(repo)
            .into_iter()
            .filter(|d| d.join("pubspec.yaml").is_file())
            .map(|d| Generator::start(repo, d, cfg))
            .collect();
        (!gens.is_empty()).then(|| Arc::new(Generators(gens)))
    }

    /// The generator of the package that owns `file` (its nearest `pubspec.yaml`), if that package
    /// runs one.
    pub fn for_file(&self, file: &Path) -> Option<&Arc<Generator>> {
        let pkg = file
            .ancestors()
            .skip(1)
            .find(|d| d.join("pubspec.yaml").is_file())?;
        self.0.iter().find(|g| g.dir == pkg)
    }

    pub fn stop(&self) {
        for g in &self.0 {
            g.stop();
        }
    }

    /// Relaunches all and waits for each first build. Returns whether all succeeded.
    pub fn relaunch_and_wait(&self, deps_changed: bool, timeout: Duration) -> Option<bool> {
        let before: Vec<u64> = self.0.iter().map(|g| g.builds()).collect();
        for g in &self.0 {
            g.relaunch(deps_changed);
        }
        let t = Instant::now();
        let mut ok = true;
        for (g, n) in self.0.iter().zip(before) {
            ok &= g.wait(n, timeout.saturating_sub(t.elapsed()))?;
        }
        Some(ok)
    }
}

fn read(
    out: impl BufRead,
    state: &Arc<(Mutex<State>, Condvar)>,
    label: &str,
    stamp: Option<&Stamp>,
    dir: &Path,
) {
    let (lock, cv) = &**state;
    let mut errors = 0;
    // When the current build started: its first output line. (Subtracting the reported duration
    // is too coarse: it rounds to seconds and a quick build would look older than the change.)
    let mut building_since: Option<SystemTime> = None;
    for l in out.lines().map_while(Result::ok) {
        let t = l.trim();
        if building_since.is_none() && !t.is_empty() {
            building_since = Some(SystemTime::now());
        }
        let done_ok = t.starts_with("Built with build_runner") || t.contains("Succeeded after");
        let done_fail = t.starts_with("Failed to build") || t.contains("Failed after");
        if !done_ok
            && !done_fail
            && (t.contains("SEVERE") || t.starts_with("E ") || t.starts_with("[SEVERE]"))
        {
            errors += 1;
            if errors <= 5 {
                println!("🧬🔴 [{label}] {t}");
            }
        }
        if done_ok || done_fail {
            let ok = done_ok && errors == 0;
            let mut st = lock.lock().unwrap();
            st.builds += 1;
            st.last_ok = ok;
            let start = building_since.take().unwrap_or_else(SystemTime::now);
            st.history.push((start, ok));
            if st.history.len() > 50 {
                st.history.remove(0);
            }
            cv.notify_all();
            drop(st);
            println!("🧬 [{label}] {t}");
            if let (true, Some(s)) = (ok, stamp) {
                write_stamp(dir, s, build_secs(t));
            }
            errors = 0;
        }
    }
}

/// `Built with build_runner in 34s; …` → 34.
fn build_secs(line: &str) -> u64 {
    line.split(" in ")
        .nth(1)
        .and_then(|s| s.split('s').next())
        .and_then(|n| n.trim().parse().ok())
        .unwrap_or(0)
}

/// Writes the stamp with the build's start time as mtime: whatever was edited after it still
/// counts as pending for the repo's own generate step.
fn write_stamp(dir: &Path, s: &Stamp, secs: u64) {
    let Some((prog, args)) = s.command.split_first() else {
        return;
    };
    let Ok(out) = Command::new(prog).args(args).current_dir(dir).output() else {
        return;
    };
    let file = dir.join(&s.file);
    if !out.status.success() || std::fs::write(&file, &out.stdout).is_err() {
        return;
    }
    let start = SystemTime::now() - Duration::from_secs(secs + 1);
    if let Ok(f) = std::fs::File::options().write(true).open(&file) {
        let _ = f.set_modified(start);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_seconds_from_both_formats() {
        assert_eq!(
            build_secs("Built with build_runner/aot in 34s; wrote 1930 outputs."),
            34
        );
        assert_eq!(build_secs("Built with build_runner in 5s; wrote 2 outputs."), 5);
        assert_eq!(build_secs("garbage"), 0);
    }
}
