//! End-to-end checks of the CLI against a fake Flutter project (no Flutter SDK needed).

use std::path::Path;
use std::process::Command;

fn chispa(dir: &Path, args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_chispa"))
        .args(args)
        .current_dir(dir)
        .env("HOME", dir.join("home"))
        .env("XDG_CACHE_HOME", dir.join("cache"))
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
    (out.status.success(), text)
}

fn project() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    std::fs::write(
        p.join("pubspec.yaml"),
        "name: demo\ndev_dependencies:\n  build_runner: any\n",
    )
    .unwrap();
    std::fs::write(p.join("pubspec.lock"), "lock").unwrap();
    std::fs::create_dir_all(p.join("ios/Runner")).unwrap();
    std::fs::write(p.join("ios/Runner/Info.plist"), "plist").unwrap();
    std::fs::create_dir_all(p.join("android/app")).unwrap();
    std::fs::write(p.join("android/app/build.gradle"), "gradle").unwrap();
    std::fs::create_dir_all(p.join("lib/src")).unwrap();
    std::fs::create_dir_all(p.join("home")).unwrap();
    d
}

#[test]
fn usage_and_version() {
    let d = project();
    let (ok, out) = chispa(d.path(), &[]);
    assert!(ok && out.contains("chispa run"));
    let (ok, out) = chispa(d.path(), &["--version"]);
    assert!(ok && out.starts_with("chispa "));
}

#[test]
fn works_from_a_subdirectory_with_defaults() {
    let d = project();
    let (ok, out) = chispa(&d.path().join("lib/src"), &["fingerprint"]);
    assert!(ok, "{out}");
    assert!(out.contains("defaults (no chispa.toml)"), "{out}");
    assert!(out.contains("ios ·") && out.contains("no cached binary"), "{out}");
}

#[test]
fn init_writes_a_config_that_is_then_used() {
    let d = project();
    let (ok, out) = chispa(d.path(), &["init"]);
    assert!(ok, "{out}");
    let (ok, _) = chispa(d.path(), &["init"]);
    assert!(!ok, "init must not overwrite");
    std::fs::write(
        d.path().join("chispa.toml"),
        "flutter_args = [\"--flavor\", \"dev\"]\n",
    )
    .unwrap();
    let (ok, out) = chispa(d.path(), &["config"]);
    assert!(
        ok && out.contains("chispa.toml") && out.contains("\"dev\""),
        "{out}"
    );
}

#[test]
fn user_config_by_repo_path() {
    let d = project();
    let cfg_dir = d.path().join("config/chispa");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let repo = d.path().canonicalize().unwrap();
    std::fs::write(
        cfg_dir.join("config.toml"),
        format!(
            "[projects.\"{}\"]\nbundle_id = \"com.example.x\"\n",
            repo.display()
        ),
    )
    .unwrap();
    let (ok, out) = chispa(&repo, &["config"]);
    assert!(ok && out.contains("com.example.x"), "{out}");
}

#[test]
fn bad_config_is_reported() {
    let d = project();
    std::fs::write(d.path().join("chispa.toml"), "no_such_key = 1\n").unwrap();
    let (ok, out) = chispa(d.path(), &["config"]);
    assert!(!ok && out.contains("no_such_key"), "{out}");
}

#[test]
fn adopt_then_fingerprint_reports_cached_android_binary() {
    let d = project();
    let apk_dir = d.path().join("build/app/outputs/flutter-apk");
    std::fs::create_dir_all(&apk_dir).unwrap();
    std::fs::write(apk_dir.join("app-debug.apk"), "apk").unwrap();
    let (ok, out) = chispa(d.path(), &["adopt", "--android"]);
    assert!(ok && out.contains("cached"), "{out}");
    let (ok, out) = chispa(d.path(), &["fingerprint", "--android"]);
    assert!(ok && out.contains("binary cached"), "{out}");
    // A native change invalidates it.
    std::fs::write(d.path().join("android/app/build.gradle"), "gradle 2").unwrap();
    let (_, out) = chispa(d.path(), &["fingerprint", "--android"]);
    assert!(out.contains("no cached binary"), "{out}");
}

#[test]
fn control_commands_without_a_session_fail_cleanly() {
    let d = project();
    let (ok, out) = chispa(d.path(), &["status"]);
    assert!(!ok && out.contains("no chispa session"), "{out}");
}
