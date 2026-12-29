//! chispa: a hot debug loop for Flutter apps, for people and for agents.
//!
//! - Keeps one `flutter run --machine` session alive and drives it over JSON-RPC, in the foreground
//!   (`run`) or in the background (`up`), with a control socket, a log buffer and an MCP server.
//! - When native code did not change (a fingerprint of `ios/` or `android/`, `pubspec.lock`, the run
//!   arguments…), it reinstalls a binary built before, shared by every clone of the project.
//! - `apply` (or a save, in `run`) picks hot reload or restart, waiting for `build_runner` when the
//!   changed files have generated parts; `check` runs only what a change can affect.
//! - `--json` on every command, for agents.

mod analyzer;
mod apply;
mod check;
mod classify;
mod config;
mod control;
mod cycles;
mod devices;
mod fingerprint;
mod generator;
mod imports;
mod mcp;
mod out;
mod paths;
mod platform;
mod session;
mod testrun;
mod tool;
mod vm;
mod watch;

use config::Config;
use platform::{Platform, Want};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const USAGE: &str = "chispa — a hot debug loop for Flutter, for people and agents

Run the app
  chispa run [-d <id>] [--android|--iphone] [--rebuild] [--no-watch] [--no-gen] [-- <flutter run args>]
                                   foreground session; reloads on save
  chispa up [same options]         background session for agents; returns once the app is up
  chispa apply [--no-analyze]      after a batch of edits: generate, reload or restart, report errors
  chispa reload | restart          force one
  chispa logs [--since <cursor>]   app and chispa log lines since a cursor
  chispa status | down             session state · stop the session and free its device

Check
  chispa check [--all] [--base [ref]] [--no-tests] [--no-analyze] [--stop]
                                   guardrails, warm analyzer and only the affected tests
  chispa check --changed <list> [--also-tests <list>] [--require-config]
                                   scoped: files changed since the caller's full gate

Binaries and setup
  chispa fingerprint [--android|--iphone]   native fingerprint and whether a binary is cached
  chispa adopt [--android|--iphone]         cache the debug binary in build/ for this fingerprint
  chispa log | init | config | mcp          cycles measured · write chispa.toml · settings · MCP server

Every command takes --json (one JSON object on stdout).
Device: a free booted iOS simulator; else a free Android device; else a free iPhone; else chispa
boots a free simulator. Settings: chispa.toml, or [projects.\"<repo path>\"] in ~/.config/chispa/config.toml.";

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(i) = args.iter().position(|a| a == "--json") {
        args.remove(i);
        out::set_json(true);
    }
    let rest = args.get(1..).unwrap_or(&[]).to_vec();
    let r = match args.first().map(String::as_str) {
        Some("run") => run(&rest),
        Some("up") => up(&rest),
        Some("down" | "stop") => down(),
        Some("status") => status(),
        Some("logs") => logs(&rest),
        Some("apply") => apply_cmd(&rest),
        Some(c @ ("reload" | "restart")) => paths::repo_root()
            .and_then(|repo| control::send(&paths::socket(&repo), c))
            .map(|r| {
                if out::json() {
                    println!("{}", json!({ "ok": !r.starts_with("🔴"), "result": r }));
                } else {
                    println!("{r}");
                }
            }),
        Some("fingerprint" | "huella") => {
            with_config(|repo, cfg| show_fingerprint(repo, cfg, want_platform(&rest)))
        }
        Some("adopt" | "adoptar") => with_config(|repo, cfg| adopt(repo, cfg, want_platform(&rest))),
        Some("check") => with_config(|repo, cfg| check_cmd(repo, cfg, &rest)),
        Some("analyzer-daemon") => paths::repo_root()
            .and_then(|repo| config::load(&repo).map(|(c, _)| (repo, c)))
            .and_then(|(repo, cfg)| analyzer::daemon(&repo, &cfg)),
        Some("mcp") => mcp::serve(),
        Some("log") => paths::repo_root().map(|repo| cycles::summary(&paths::cache_dir(&repo))),
        Some("init") => init(),
        Some("config") => with_config(|_, cfg| {
            println!("{cfg:#?}");
            Ok(())
        }),
        Some("-V" | "--version") => {
            println!("chispa {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        _ => {
            println!("{USAGE}");
            Ok(())
        }
    };
    match r {
        Ok(()) => ExitCode::SUCCESS,
        // The command already printed its answer (its JSON says it failed): only the exit code.
        Err(e) if e == REPORTED => ExitCode::FAILURE,
        Err(e) => {
            if out::json() {
                println!("{}", json!({ "ok": false, "error": e }));
            } else {
                eprintln!("🔴 {e}");
            }
            ExitCode::FAILURE
        }
    }
}

/// Error marker for a command that already printed its full answer.
const REPORTED: &str = "\u{0}reported";

fn with_config(f: impl FnOnce(&Path, &Config) -> Result<(), String>) -> Result<(), String> {
    let repo = paths::repo_root()?;
    let (cfg, from) = config::load(&repo)?;
    say!("⚙️  {from}");
    f(&repo, &cfg)
}

struct Options {
    device: Option<String>,
    want: Want,
    rebuild: bool,
    watch: bool,
    generate: bool,
    flutter_args: Option<Vec<String>>,
}

fn want_platform(args: &[String]) -> Platform {
    if args.iter().any(|a| a == "--android") {
        Platform::Android
    } else if args.iter().any(|a| a == "--iphone") {
        Platform::Iphone
    } else {
        Platform::Simulator
    }
}

/// `agent`: the background session started by `up` — no watcher unless `--watch`.
fn options(args: &[String], agent: bool) -> Result<Options, String> {
    let mut o = Options {
        device: None,
        want: Want::Any,
        rebuild: false,
        watch: !agent,
        generate: true,
        flutter_args: None,
    };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-d" => o.device = Some(it.next().cloned().ok_or("-d needs a device id")?),
            "--android" => o.want = Want::Android,
            "--iphone" => o.want = Want::Iphone,
            "--rebuild" => o.rebuild = true,
            "--no-watch" => o.watch = false,
            "--watch" => o.watch = true,
            "--no-gen" => o.generate = false,
            "--agent" => {}
            "--" => o.flutter_args = Some(it.by_ref().cloned().collect()),
            other => return Err(format!("unknown option: {other}\n\n{USAGE}")),
        }
    }
    Ok(o)
}

/// `<cache>/apps/<platform>-<fingerprint>`: one binary per platform and native state, shared by
/// every clone and worktree of the project (the fingerprint already says the native side matches).
fn cached_dir(platform: Platform, hash: &str) -> PathBuf {
    paths::cache_base()
        .join("apps")
        .join(format!("{}-{hash}", platform.name()))
}

fn run(args: &[String]) -> Result<(), String> {
    let agent = args.iter().any(|a| a == "--agent");
    let o = options(args, agent)?;
    let repo = paths::repo_root()?;
    let (mut cfg, from) = config::load(&repo)?;
    if let Some(a) = o.flutter_args.clone() {
        cfg.flutter_args = a;
    }
    println!("⚙️  {from}");
    let cache = paths::cache_dir(&repo);
    let (device, platform, lock) = platform::resolve(o.device.clone(), o.want)?;
    println!("📱 {device} ({})", platform.name());
    platform.prepare(&device, &cfg);

    let fp = fingerprint::native(&repo, platform, &cfg.fingerprint_extra, &cfg.flutter_args);
    let saved = cached_dir(platform, &fp.hash);
    let binary = std::fs::read_dir(&saved).ok().and_then(|rd| {
        rd.flatten()
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|e| e == platform.extension()))
    });
    let reuse = binary.filter(|_| !o.rebuild);

    // The Dart side before anything compiles: stored with a fresh binary, compared with a cached one.
    let dirs = cfg.watch_dirs(&repo);
    let dart_now = fingerprint::dart(&repo, &dirs, &cfg.flutter_args);
    let dart_same = reuse.is_some()
        && std::fs::read_to_string(saved.join("dart.hash")).is_ok_and(|h| h.trim() == dart_now);
    if reuse.is_some() && !dart_same {
        println!("⏳ Dart changed since this binary was built: the app starts paused and runs");
        println!("   today's code right after a restart, so the old version never shows up.");
    }
    let mut flutter_args = cfg.flutter_args.clone();
    let kind = match &reuse {
        Some(bin) => {
            println!(
                "⚡ native unchanged (fingerprint {}): reinstalling {}",
                fp.hash,
                bin.display()
            );
            flutter_args.push(format!("--use-application-binary={}", bin.display()));
            if !dart_same {
                flutter_args.push("--start-paused".into());
            }
            "launch-cached"
        }
        None => {
            let why = if o.rebuild {
                "--rebuild"
            } else {
                "no cached binary"
            };
            println!("🔨 native fingerprint {} ({why}): full build", fp.hash);
            "launch-build"
        }
    };

    // Generators start before the app: their first build runs in parallel with it.
    let gens = if o.generate {
        generator::Generators::start(&repo, &cfg)
    } else {
        None
    };
    let mut flutter = tool::flutter(&repo, &cfg);
    flutter.current_dir(&repo);
    let s = session::Session::spawn(flutter, &device, &flutter_args)?;
    let ctx = Arc::new(apply::Ctx {
        repo: repo.clone(),
        cache: cache.clone(),
        cfg: cfg.clone(),
        device: device.clone(),
        platform: platform.name().into(),
        session: s.clone(),
        gens: gens.clone(),
        snapshot: Mutex::new(BTreeMap::new()),
        seen: Mutex::new(HashMap::new()),
        applies: Mutex::new(0),
    });
    // Ctrl-C (or a SIGTERM/SIGHUP) must not leave orphans: the generators and flutter run in their
    // own process groups, so the terminal's SIGINT never reaches them.
    {
        let (s, gens, sock, lock_file) = (s.clone(), gens.clone(), paths::socket(&repo), lock.path());
        let stopping = std::sync::atomic::AtomicBool::new(false);
        let _ = ctrlc::set_handler(move || {
            // A second Ctrl-C quits at once, whatever is still shutting down.
            if stopping.swap(true, std::sync::atomic::Ordering::SeqCst) {
                std::process::exit(130);
            }
            println!("\n🛑 stopping chispa… (Ctrl-C again to quit now)");
            if let Some(g) = &gens {
                g.stop();
            }
            s.stop();
            let _ = std::fs::remove_file(&sock);
            let _ = std::fs::remove_file(&lock_file);
            std::process::exit(130);
        });
    }
    control::serve(paths::socket(&repo), ctx.clone())?;
    if !s.wait_started(Duration::from_secs(1800)) {
        return Err("the app never started (see the output above)".into());
    }
    let secs = s.t0.elapsed().as_secs_f64();
    cycles::record(&cache, &format!("{kind}-{}", platform.name()), secs, &fp.hash);
    s.emit(&format!("🚀 app up in {secs:.1} s ({kind}, {})", platform.name()));
    platform.grant(&device, &cfg);

    if reuse.is_some() && !dart_same {
        // The binary carries the Dart code from when it was built, and the app is paused before
        // main(). Unset the pause flag (or later restarts would pause too), then restart: the
        // first code that runs is today's.
        let ws = s.state.0.lock().unwrap().ws_uri.clone();
        let unpaused = ws.as_deref().map(|ws| {
            vm::call(
                ws,
                "setFlag",
                json!({ "name": "pause_isolates_on_start", "value": "false" }),
            )
        });
        s.emit(&control::step(
            &s,
            &cache,
            true,
            "load current Dart over the cached binary",
        ));
        if !matches!(unpaused, Some(Ok(_))) {
            resume_paused(ws.as_deref());
        }
        s.emit("✅ ready: the app runs the current code");
    } else if reuse.is_some() {
        s.emit("✅ ready: the cached binary already has the current Dart code (no restart)");
    } else if let Some(built) = platform.built(&repo, cfg.flavor().as_deref()) {
        save(&built, &saved, platform, Some(&dart_now));
        s.emit("✅ ready");
    } else {
        s.emit("✅ ready");
    }
    // What `apply` compares against: the code as it is now that the app runs it.
    *ctx.snapshot.lock().unwrap() = apply::snapshot(&cfg, &repo, &BTreeMap::new());

    if o.watch {
        watch::watch(repo.clone(), dirs, cache.clone(), s.clone(), gens.clone());
        println!("👀 watching .dart files and the branch: reload or restart on save");
    }
    println!("   from another terminal: chispa apply | reload | restart | logs | status | down");
    s.wait_stopped();
    if let Some(g) = gens {
        g.stop();
    }
    let _ = std::fs::remove_file(paths::socket(&repo));
    drop(lock);
    Ok(())
}

/// `chispa up`: the same session as `run`, in the background, logging to the cache. Returns once
/// the app is up (or failed), with the device and the launch time.
fn up(args: &[String]) -> Result<(), String> {
    let repo = paths::repo_root()?;
    let sock = paths::socket(&repo);
    if let Ok(r) = control::send(&sock, "status") {
        let v: Value = serde_json::from_str(&r).unwrap_or_default();
        if v["alive"] == true {
            return print_up(&v, true);
        }
    }
    options(args, true)?; // validate before forking
    let log = paths::cache_dir(&repo).join("run.log");
    let f = std::fs::File::create(&log).map_err(|e| e.to_string())?;
    let mut child = {
        use std::os::unix::process::CommandExt;
        std::process::Command::new(std::env::current_exe().map_err(|e| e.to_string())?)
            .arg("run")
            .arg("--agent")
            .args(args)
            .current_dir(&repo)
            .stdin(std::process::Stdio::null())
            .stdout(f.try_clone().map_err(|e| e.to_string())?)
            .stderr(f)
            .process_group(0)
            .spawn()
            .map_err(|e| format!("could not start the session: {e}"))?
    };
    say!("🚀 starting in the background (log: {})", log.display());
    let t = std::time::Instant::now();
    loop {
        if let Ok(Some(_)) = child.try_wait() {
            let text = std::fs::read_to_string(&log).unwrap_or_default();
            let tail: Vec<&str> = text
                .lines()
                .rev()
                .take(25)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            return Err(format!(
                "the session ended before the app was up:\n{}",
                tail.join("\n")
            ));
        }
        if let Ok(r) = control::send(&sock, "status") {
            let v: Value = serde_json::from_str(&r).unwrap_or_default();
            // Up means started and past the post-launch restart, if any ("ready" in the log).
            let ready = std::fs::read_to_string(&log).is_ok_and(|l| l.contains("✅ ready"));
            if v["started"] == true && ready {
                let mut v = v;
                v["launch_secs"] = json!((t.elapsed().as_secs_f64() * 10.0).round() / 10.0);
                v["log"] = json!(log);
                return print_up(&v, false);
            }
        }
        if t.elapsed() > Duration::from_secs(1800) {
            return Err("the app did not come up in 30 min".into());
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

fn print_up(v: &Value, already: bool) -> Result<(), String> {
    if out::json() {
        let mut v = v.clone();
        v["already_running"] = json!(already);
        println!("{v}");
    } else {
        let what = if already { "already running" } else { "up" };
        println!(
            "✅ {what} on {} ({}){}",
            v["device"].as_str().unwrap_or("?"),
            v["platform"].as_str().unwrap_or("?"),
            v["launch_secs"]
                .as_f64()
                .map(|s| format!(" in {s:.1} s"))
                .unwrap_or_default()
        );
        println!("   next: edit files, then `chispa apply` · `chispa logs` · `chispa down`");
    }
    Ok(())
}

fn down() -> Result<(), String> {
    let repo = paths::repo_root()?;
    let r = control::send(&paths::socket(&repo), "stop")?;
    if out::json() {
        println!("{}", json!({ "stopped": r == "stopped" }));
    } else {
        println!("🛑 {r}");
    }
    Ok(())
}

fn status() -> Result<(), String> {
    let repo = paths::repo_root()?;
    match control::send(&paths::socket(&repo), "status") {
        Ok(r) => {
            if out::json() {
                println!("{r}");
            } else {
                let v: Value = serde_json::from_str(&r).unwrap_or_default();
                println!(
                    "alive: {} · started: {} · {} ({}) · up {} s · {} applies · vm: {}",
                    v["alive"],
                    v["started"],
                    v["device"].as_str().unwrap_or("?"),
                    v["platform"].as_str().unwrap_or("?"),
                    v["uptime_secs"],
                    v["applies"],
                    v["vm_service"].as_str().unwrap_or("-")
                );
            }
            Ok(())
        }
        Err(_) if out::json() => {
            println!("{}", json!({ "alive": false }));
            Err("no chispa session running for this checkout".into())
        }
        Err(e) => Err(e),
    }
}

fn logs(args: &[String]) -> Result<(), String> {
    let repo = paths::repo_root()?;
    let since = args
        .iter()
        .position(|a| a == "--since")
        .and_then(|i| args.get(i + 1))
        .and_then(|n| n.parse::<u64>().ok())
        .unwrap_or(0);
    let r = control::send(&paths::socket(&repo), &format!("logs {since}"))?;
    if out::json() {
        println!("{r}");
    } else {
        let v: Value = serde_json::from_str(&r).unwrap_or_default();
        for l in v["lines"].as_array().into_iter().flatten() {
            println!("{}", l["text"].as_str().unwrap_or(""));
        }
        println!("— next: chispa logs --since {}", v["next"]);
    }
    Ok(())
}

fn apply_cmd(args: &[String]) -> Result<(), String> {
    let repo = paths::repo_root()?;
    let analyze = if args.iter().any(|a| a == "--no-analyze") {
        "0"
    } else {
        "1"
    };
    let r = control::send(&paths::socket(&repo), &format!("apply {analyze}"))?;
    let v: Value = serde_json::from_str(&r).map_err(|_| r.clone())?;
    if out::json() {
        println!("{v}");
    } else if v["files"].as_array().is_some_and(|f| f.is_empty())
        && v["applied"] == false
        && v["error"].is_null()
    {
        println!("· {}", v["reason"].as_str().unwrap_or("nothing to apply"));
    } else {
        println!(
            "{} {} ({}) · {} file(s){}",
            if v["applied"] == true { "✅" } else { "🔴" },
            v["step"].as_str().unwrap_or("?"),
            v["reason"].as_str().unwrap_or(""),
            v["files"].as_array().map_or(0, |f| f.len()),
            v["secs"]
                .as_f64()
                .map(|s| format!(" · {s:.2} s"))
                .unwrap_or_default()
        );
        if let Some(e) = v["error"].as_str() {
            println!("   error: {e}");
        }
        for e in v["app_errors"].as_array().into_iter().flatten() {
            println!("   {}", e.as_str().unwrap_or(""));
        }
        for d in v["diagnostics"].as_array().into_iter().flatten() {
            println!(
                "   {} • {}:{} • {}",
                d["severity"].as_str().unwrap_or(""),
                d["file"].as_str().unwrap_or(""),
                d["line"],
                d["message"].as_str().unwrap_or("")
            );
        }
    }
    if v["applied"] == false && !v["error"].is_null() {
        Err(if out::json() {
            REPORTED.into()
        } else {
            "apply failed".into()
        })
    } else {
        Ok(())
    }
}

/// Fallback when the pause flag could not be unset: resume every isolate paused at start.
fn resume_paused(ws: Option<&str>) {
    let Some(ws) = ws else { return };
    let Ok(v) = vm::call(ws, "getVM", serde_json::json!({})) else {
        return;
    };
    for iso in v["isolates"].as_array().into_iter().flatten() {
        let id = iso["id"].as_str().unwrap_or_default();
        let paused = vm::call(ws, "getIsolate", serde_json::json!({ "isolateId": id }))
            .is_ok_and(|i| i["pauseEvent"]["kind"] == "PauseStart");
        if paused {
            let _ = vm::call(ws, "resume", serde_json::json!({ "isolateId": id }));
        }
    }
}

fn check_cmd(repo: &Path, cfg: &Config, args: &[String]) -> Result<(), String> {
    if args.iter().any(|a| a == "--stop") {
        let stopped = analyzer::stop(repo);
        if out::json() {
            println!("{}", serde_json::json!({ "stopped": stopped }));
        } else {
            println!(
                "{}",
                if stopped {
                    "🛑 analyzer stopped"
                } else {
                    "no analyzer running"
                }
            );
        }
        return Ok(());
    }
    let mut changed: Option<PathBuf> = None;
    let mut extra: Option<PathBuf> = None;
    let mut base: Option<String> = None;
    let mut it = args.iter().peekable();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--all" | "--no-tests" | "--no-analyze" | "--require-config" => {}
            "--base" => {
                let next = it.next_if(|n| !n.starts_with("--")).cloned();
                base = Some(next.unwrap_or_default());
            }
            "--changed" => changed = it.next().map(PathBuf::from),
            "--also-tests" => extra = it.next().map(PathBuf::from),
            _ => return Err(format!("unknown option: {a}")),
        }
    }
    let scoped = changed.is_some() || extra.is_some();
    if !scoped {
        let o = check::Options {
            all: args.iter().any(|a| a == "--all"),
            tests: !args.iter().any(|a| a == "--no-tests"),
            analyze: !args.iter().any(|a| a == "--no-analyze"),
            scope: None,
            base,
        };
        return if check::run(repo, cfg, &o)? {
            Ok(())
        } else {
            Err(if out::json() {
                REPORTED.into()
            } else {
                "check failed".into()
            })
        };
    }
    // A scoped check is a contract with a caller (a gate that ran the full suite earlier): the last
    // line says `chispa-check: green` or `chispa-check: red`, exit 0 or 1. Anything that keeps it
    // from answering exits 3 without that line, and the caller runs its full gate instead.
    let cannot = |e: String| -> ! {
        eprintln!("🔴 {e}");
        println!("chispa-check: cannot");
        std::process::exit(3)
    };
    if args.iter().any(|a| a == "--require-config") && !config::found(repo) {
        cannot("no chispa config for this repo (--require-config)".into());
    }
    let Some(changed) = changed else {
        cannot("--also-tests needs --changed".into())
    };
    let scope = testrun::Scope::from_files(repo, &changed, extra.as_deref()).unwrap_or_else(|e| cannot(e));
    let o = check::Options {
        all: false,
        tests: !args.iter().any(|a| a == "--no-tests"),
        analyze: !args.iter().any(|a| a == "--no-analyze"),
        scope: Some(scope),
        base: None,
    };
    match check::run(repo, cfg, &o) {
        Ok(true) => {
            println!("chispa-check: green");
            Ok(())
        }
        Ok(false) => {
            println!("chispa-check: red");
            Err("check failed".into())
        }
        Err(e) => cannot(e),
    }
}

fn show_fingerprint(repo: &Path, cfg: &Config, platform: Platform) -> Result<(), String> {
    let fp = fingerprint::native(repo, platform, &cfg.fingerprint_extra, &cfg.flutter_args);
    let dir = cached_dir(platform, &fp.hash);
    let cached = dir.is_dir();
    let dart = fingerprint::dart(repo, &cfg.watch_dirs(repo), &cfg.flutter_args);
    let same = std::fs::read_to_string(dir.join("dart.hash")).is_ok_and(|h| h.trim() == dart);
    if out::json() {
        println!(
            "{}",
            json!({
                "platform": platform.name(), "native": fp.hash, "native_files": fp.files, "cached": cached,
                "dart": dart, "dart_matches_cached": same,
            })
        );
    } else {
        println!(
            "{} · {} · {} files · {}",
            platform.name(),
            fp.hash,
            fp.files,
            if cached {
                "✅ binary cached"
            } else {
                "no cached binary"
            }
        );
        let verdict = if same {
            "matches the cached binary (no restart on launch)"
        } else {
            "differs from the cached binary (restart on launch)"
        };
        println!("dart · {dart} · {verdict}");
    }
    Ok(())
}

/// Caches the binary already in `build/` for the current fingerprint. Only right if it was built
/// with the current native code: chispa cannot know, the caller asserts it.
fn adopt(repo: &Path, cfg: &Config, platform: Platform) -> Result<(), String> {
    let bin = platform
        .built(repo, cfg.flavor().as_deref())
        .ok_or("no debug binary in build/ for this platform")?;
    let fp = fingerprint::native(repo, platform, &cfg.fingerprint_extra, &cfg.flutter_args);
    let dest = cached_dir(platform, &fp.hash);
    save(&bin, &dest, platform, None);
    if out::json() {
        println!("{}", json!({ "cached": dest }));
    }
    Ok(())
}

/// Keeps the binary (cloned, not copied, where the filesystem allows) atomically: built in a temp
/// dir and renamed, so two sessions saving at once never leave a half-copied app. Keeps the 6
/// newest per platform.
fn save(bin: &Path, dest: &Path, platform: Platform, dart_hash: Option<&str>) {
    let apps = dest.parent().unwrap_or(Path::new(".")).to_path_buf();
    let tmp = apps.join(format!(".tmp-{}-{}", std::process::id(), platform.name()));
    let _ = std::fs::remove_dir_all(&tmp);
    let _ = std::fs::create_dir_all(&tmp);
    let mut ok = paths::clone_into(bin, &tmp);
    if let Some(h) = dart_hash {
        let _ = std::fs::write(tmp.join("dart.hash"), h);
    }
    if ok {
        let _ = std::fs::remove_dir_all(dest);
        ok = std::fs::rename(&tmp, dest).is_ok();
    }
    let _ = std::fs::remove_dir_all(&tmp);
    say!(
        "{} binary at {}",
        if ok {
            "💾 cached"
        } else {
            "🔴 could not cache the"
        },
        dest.display()
    );
    let prefix = format!("{}-", platform.name());
    let Ok(rd) = std::fs::read_dir(&apps) else { return };
    let mut dirs: Vec<_> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(&prefix))
        })
        .collect();
    dirs.sort_by_key(|p| std::cmp::Reverse(p.metadata().and_then(|m| m.modified()).ok()));
    for old in dirs.iter().skip(6) {
        let _ = std::fs::remove_dir_all(old);
    }
}

fn init() -> Result<(), String> {
    let repo = paths::repo_root()?;
    let f = repo.join("chispa.toml");
    if f.exists() {
        return Err(format!("{} already exists", f.display()));
    }
    std::fs::write(&f, config::TEMPLATE).map_err(|e| e.to_string())?;
    println!("✅ wrote {}", f.display());
    Ok(())
}
