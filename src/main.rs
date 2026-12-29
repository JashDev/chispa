//! chispa: a hot debug loop for Flutter apps.
//!
//! - Keeps one `flutter run --machine` session alive and drives it over JSON-RPC.
//! - When native code did not change (a fingerprint of `ios/` or `android/`, `pubspec.lock`…), it
//!   reinstalls the binary built before instead of going through Xcode or Gradle.
//! - On save it picks hot reload or hot restart (enum values, static fields, top-level variables
//!   and `main` need a restart), waiting for `build_runner` when the file has generated parts.
//! - Records every cycle so the gain is measured, not guessed.

mod analyzer;
mod check;
mod classify;
mod config;
mod control;
mod cycles;
mod fingerprint;
mod generator;
mod imports;
mod paths;
mod platform;
mod session;
mod testrun;
mod tool;
mod vm;
mod watch;

use config::Config;
use platform::{Platform, Want};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

const USAGE: &str = "chispa — a hot debug loop for Flutter

  chispa run [-d <id>] [--android|--iphone] [--rebuild] [--no-watch] [--no-gen] [-- <flutter run args>]
  chispa reload | restart | status | stop   (talks to the running session of this checkout)
  chispa fingerprint [--android|--iphone]   (native fingerprint and whether a binary is cached)
  chispa adopt [--android|--iphone]         (caches the debug binary in build/ for the current fingerprint)
  chispa check [--all] [--no-tests] [--no-analyze] [--stop]
  chispa check --changed <list> [--also-tests <list>] [--require-config]
                                            (scoped: files changed since the caller's full gate)
                                            (guardrails, warm analyzer and only the affected tests)
  chispa log                                (summary of measured cycles)
  chispa init                               (writes a commented chispa.toml)
  chispa config                             (shows the config in use and where it came from)

Device: the booted iOS simulator; else the first Android device; else the first iPhone.
Settings: chispa.toml in the repo, or [projects.\"<repo path>\"] in ~/.config/chispa/config.toml.";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rest = args.get(1..).unwrap_or(&[]);
    let r = match args.first().map(String::as_str) {
        Some("run") => run(rest),
        Some(c @ ("reload" | "restart" | "status" | "stop")) => paths::repo_root()
            .and_then(|repo| control::send(&paths::socket(&repo), c))
            .map(|r| println!("{r}")),
        Some("fingerprint" | "huella") => {
            with_config(|repo, cfg| show_fingerprint(repo, cfg, want_platform(rest)))
        }
        Some("adopt" | "adoptar") => with_config(|repo, cfg| adopt(repo, cfg, want_platform(rest))),
        Some("check") => with_config(|repo, cfg| check_cmd(repo, cfg, rest)),
        Some("analyzer-daemon") => paths::repo_root()
            .and_then(|repo| config::load(&repo).map(|(c, _)| (repo, c)))
            .and_then(|(repo, cfg)| analyzer::daemon(&repo, &cfg)),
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
        Err(e) => {
            eprintln!("🔴 {e}");
            ExitCode::FAILURE
        }
    }
}

fn with_config(f: impl FnOnce(&Path, &Config) -> Result<(), String>) -> Result<(), String> {
    let repo = paths::repo_root()?;
    let (cfg, from) = config::load(&repo)?;
    println!("⚙️  {from}");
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

fn options(args: &[String]) -> Result<Options, String> {
    let mut o = Options {
        device: None,
        want: Want::Any,
        rebuild: false,
        watch: true,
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
            "--no-gen" => o.generate = false,
            "--" => o.flutter_args = Some(it.by_ref().cloned().collect()),
            other => return Err(format!("unknown option: {other}\n\n{USAGE}")),
        }
    }
    Ok(o)
}

/// `apps/<platform>-<fingerprint>`: one binary per platform and native state.
fn cached_dir(cache: &Path, platform: Platform, hash: &str) -> PathBuf {
    cache.join("apps").join(format!("{}-{hash}", platform.name()))
}

fn run(args: &[String]) -> Result<(), String> {
    let o = options(args)?;
    let repo = paths::repo_root()?;
    let (mut cfg, from) = config::load(&repo)?;
    if let Some(a) = o.flutter_args.clone() {
        cfg.flutter_args = a;
    }
    println!("⚙️  {from}");
    let cache = paths::cache_dir(&repo);
    let (device, platform) = platform::resolve(o.device.clone(), o.want)?;
    println!("📱 {device} ({})", platform.name());
    platform.prepare(&device, &cfg);

    let fp = fingerprint::native(&repo, platform, &cfg.fingerprint_extra);
    let saved = cached_dir(&cache, platform, &fp.hash);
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
    let gens = if o.watch && o.generate {
        generator::Generators::start(&repo, &cfg)
    } else {
        None
    };
    let mut flutter = tool::flutter(&repo, &cfg);
    flutter.current_dir(&repo);
    let s = session::Session::spawn(flutter, &device, &flutter_args)?;
    // Ctrl-C (or a SIGTERM/SIGHUP) must not leave orphans: the generators run in their own
    // process group, so the terminal's SIGINT never reaches them.
    {
        let (s, gens, sock) = (s.clone(), gens.clone(), paths::socket(&repo));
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
            std::process::exit(130);
        });
    }
    control::serve(paths::socket(&repo), cache.clone(), s.clone())?;
    if !s.wait_started(Duration::from_secs(1800)) {
        return Err("the app never started (see the output above)".into());
    }
    let secs = s.t0.elapsed().as_secs_f64();
    cycles::record(&cache, &format!("{kind}-{}", platform.name()), secs, &fp.hash);
    println!("🚀 app up in {secs:.1} s ({kind}, {})", platform.name());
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
                serde_json::json!({ "name": "pause_isolates_on_start", "value": "false" }),
            )
        });
        println!(
            "{}",
            control::step(&s, &cache, true, "load current Dart over the cached binary")
        );
        if !matches!(unpaused, Some(Ok(_))) {
            resume_paused(ws.as_deref());
        }
        println!("✅ ready: the app runs the current code");
    } else if reuse.is_some() {
        println!("✅ ready: the cached binary already has the current Dart code (no restart)");
    } else if let Some(built) = platform.built(&repo, cfg.flavor().as_deref()) {
        save(&built, &saved, &cache, platform);
        let _ = std::fs::write(saved.join("dart.hash"), &dart_now);
    }

    if o.watch {
        watch::watch(repo.clone(), dirs, cache.clone(), s.clone(), gens.clone());
        println!("👀 watching .dart files and the branch: reload or restart on save");
    }
    println!("   from another terminal: chispa reload | restart | status | stop");
    s.wait_stopped();
    if let Some(g) = gens {
        g.stop();
    }
    let _ = std::fs::remove_file(paths::socket(&repo));
    Ok(())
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
        println!(
            "{}",
            if stopped {
                "🛑 analyzer stopped"
            } else {
                "no analyzer running"
            }
        );
        return Ok(());
    }
    let mut changed: Option<PathBuf> = None;
    let mut extra: Option<PathBuf> = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--all" | "--no-tests" | "--no-analyze" | "--require-config" => {}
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
        };
        return if check::run(repo, cfg, &o)? {
            Ok(())
        } else {
            Err("check failed".into())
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
    let fp = fingerprint::native(repo, platform, &cfg.fingerprint_extra);
    let dir = cached_dir(&paths::cache_dir(repo), platform, &fp.hash);
    let cached = if dir.is_dir() {
        "✅ binary cached"
    } else {
        "no cached binary"
    };
    println!(
        "{} · {} · {} files · {cached}",
        platform.name(),
        fp.hash,
        fp.files
    );
    let t = std::time::Instant::now();
    let dart = fingerprint::dart(repo, &cfg.watch_dirs(repo), &cfg.flutter_args);
    let same = std::fs::read_to_string(dir.join("dart.hash")).is_ok_and(|h| h.trim() == dart);
    let verdict = if same {
        "matches the cached binary (no restart on launch)"
    } else {
        "differs from the cached binary (restart on launch)"
    };
    println!("dart · {dart} · {verdict} · {:.2} s", t.elapsed().as_secs_f64());
    Ok(())
}

/// Caches the binary already in `build/` for the current fingerprint. Only right if it was built
/// with the current native code: chispa cannot know, the caller asserts it.
fn adopt(repo: &Path, cfg: &Config, platform: Platform) -> Result<(), String> {
    let bin = platform
        .built(repo, cfg.flavor().as_deref())
        .ok_or("no debug binary in build/ for this platform")?;
    let fp = fingerprint::native(repo, platform, &cfg.fingerprint_extra);
    let cache = paths::cache_dir(repo);
    save(&bin, &cached_dir(&cache, platform, &fp.hash), &cache, platform);
    Ok(())
}

/// Keeps the binary (cloned, not copied, where the filesystem allows) and the 3 newest per platform.
fn save(bin: &Path, dest: &Path, cache: &Path, platform: Platform) {
    // An existing binary for this fingerprint is replaced whole (`cp -R` would nest it).
    let _ = std::fs::remove_dir_all(dest);
    let _ = std::fs::create_dir_all(dest);
    let ok = paths::clone_into(bin, dest);
    println!(
        "{} binary at {}",
        if ok {
            "💾 cached"
        } else {
            "🔴 could not cache the"
        },
        dest.display()
    );
    let prefix = format!("{}-", platform.name());
    let Ok(rd) = std::fs::read_dir(cache.join("apps")) else {
        return;
    };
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
    for old in dirs.iter().skip(3) {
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
