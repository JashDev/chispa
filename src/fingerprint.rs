//! The native fingerprint: a hash of everything that forces an Xcode or Gradle rebuild. While it
//! doesn't change, the binary built before is still good and gets reinstalled instead.

use crate::paths::hex;
use crate::platform::Platform;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Files always counted, besides the platform folder and `fingerprint_extra`.
const ALWAYS: &[&str] = &["pubspec.lock", ".fvmrc"];
/// Used only outside git: build outputs and tool caches, not inputs.
const SKIP_DIRS: &[&str] = &[
    "Pods",
    "build",
    ".symlinks",
    "ephemeral",
    "xcuserdata",
    "DerivedData",
    ".gradle",
    ".cxx",
    ".dart_tool",
    ".git",
    ".idea",
    ".kotlin",
];

pub struct Fingerprint {
    pub hash: String,
    pub files: usize,
}

pub fn native(repo: &Path, platform: Platform, extra: &[String]) -> Fingerprint {
    let dir = platform.native_dir();
    let mut files = git_files(repo, dir).unwrap_or_else(|| {
        let mut v = Vec::new();
        walk(&repo.join(dir), &mut v);
        v
    });
    files.retain(|p| !ignored(&p.file_name().unwrap_or_default().to_string_lossy()));
    for f in ALWAYS.iter().map(|s| s.to_string()).chain(extra.iter().cloned()) {
        let p = repo.join(f);
        if p.is_file() {
            files.push(p);
        }
    }
    files.sort();
    files.dedup();
    let mut h = Sha256::new();
    for f in &files {
        let rel = f.strip_prefix(repo).unwrap_or(f);
        h.update(rel.to_string_lossy().as_bytes());
        h.update([0]);
        if let Ok(bytes) = fs::read(f) {
            h.update(&bytes);
        }
        h.update([0]);
    }
    Fingerprint {
        hash: hex(&h.finalize())[..16].to_string(),
        files: files.len(),
    }
}

/// Tracked plus untracked-but-not-ignored files: the repo's own `.gitignore` decides what is an
/// input and what is build output.
fn git_files(repo: &Path, dir: &str) -> Option<Vec<PathBuf>> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["ls-files", "-co", "--exclude-standard", "--", dir])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|l| repo.join(l))
            .filter(|p| p.is_file())
            .collect(),
    )
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let name = e.file_name().to_string_lossy().to_string();
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            if !SKIP_DIRS.contains(&name.as_str()) {
                walk(&p, out);
            }
        } else if ft.is_file() {
            out.push(p);
        }
    }
}

/// What Flutter rewrites on every `run`/`build` without the native side changing (in case the
/// repo doesn't gitignore it).
fn ignored(name: &str) -> bool {
    name.starts_with("Generated")
        || name == "flutter_export_environment.sh"
        || name == "local.properties"
        || name == ".DS_Store"
        || name.ends_with(".dart")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("pubspec.yaml"), "name: x").unwrap();
        fs::write(d.path().join("pubspec.lock"), "a").unwrap();
        fs::create_dir_all(d.path().join("ios/Runner")).unwrap();
        fs::write(d.path().join("ios/Runner/Info.plist"), "plist").unwrap();
        fs::create_dir_all(d.path().join("android/app")).unwrap();
        fs::write(d.path().join("android/app/build.gradle"), "gradle").unwrap();
        d
    }

    #[test]
    fn changes_with_its_own_platform_only() {
        let d = project();
        let ios = native(d.path(), Platform::Simulator, &[]).hash;
        let and = native(d.path(), Platform::Android, &[]).hash;
        fs::write(d.path().join("android/app/build.gradle"), "gradle 2").unwrap();
        assert_eq!(native(d.path(), Platform::Simulator, &[]).hash, ios);
        assert_ne!(native(d.path(), Platform::Android, &[]).hash, and);
        fs::write(d.path().join("pubspec.lock"), "b").unwrap();
        assert_ne!(native(d.path(), Platform::Simulator, &[]).hash, ios);
    }

    #[test]
    fn generated_files_and_build_dirs_do_not_count() {
        let d = project();
        let before = native(d.path(), Platform::Simulator, &[]).hash;
        fs::write(d.path().join("ios/Runner/GeneratedPluginRegistrant.m"), "x").unwrap();
        fs::create_dir_all(d.path().join("ios/Pods")).unwrap();
        fs::write(d.path().join("ios/Pods/x"), "x").unwrap();
        assert_eq!(native(d.path(), Platform::Simulator, &[]).hash, before);
    }

    #[test]
    fn extra_files_count() {
        let d = project();
        fs::write(d.path().join("env.json"), "1").unwrap();
        let a = native(d.path(), Platform::Simulator, &["env.json".into()]).hash;
        fs::write(d.path().join("env.json"), "2").unwrap();
        assert_ne!(
            native(d.path(), Platform::Simulator, &["env.json".into()]).hash,
            a
        );
    }
}
