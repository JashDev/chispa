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

/// `args` are the `flutter run` arguments: a flavor or a define can change the native build, so a
/// binary is only reused for the same ones.
pub fn native(repo: &Path, platform: Platform, extra: &[String], args: &[String]) -> Fingerprint {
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
    for a in args {
        h.update(a.as_bytes());
        h.update([0]);
    }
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
        let ios = native(d.path(), Platform::Simulator, &[], &[]).hash;
        let and = native(d.path(), Platform::Android, &[], &[]).hash;
        fs::write(d.path().join("android/app/build.gradle"), "gradle 2").unwrap();
        assert_eq!(native(d.path(), Platform::Simulator, &[], &[]).hash, ios);
        assert_ne!(native(d.path(), Platform::Android, &[], &[]).hash, and);
        fs::write(d.path().join("pubspec.lock"), "b").unwrap();
        assert_ne!(native(d.path(), Platform::Simulator, &[], &[]).hash, ios);
    }

    #[test]
    fn generated_files_and_build_dirs_do_not_count() {
        let d = project();
        let before = native(d.path(), Platform::Simulator, &[], &[]).hash;
        fs::write(d.path().join("ios/Runner/GeneratedPluginRegistrant.m"), "x").unwrap();
        fs::create_dir_all(d.path().join("ios/Pods")).unwrap();
        fs::write(d.path().join("ios/Pods/x"), "x").unwrap();
        assert_eq!(native(d.path(), Platform::Simulator, &[], &[]).hash, before);
    }

    #[test]
    fn extra_files_count() {
        let d = project();
        fs::write(d.path().join("env.json"), "1").unwrap();
        let a = native(d.path(), Platform::Simulator, &["env.json".into()], &[]).hash;
        fs::write(d.path().join("env.json"), "2").unwrap();
        assert_ne!(
            native(d.path(), Platform::Simulator, &["env.json".into()], &[]).hash,
            a
        );
    }
}

/// A hash of the Dart side as `flutter run` would compile it: every `.dart` file under the
/// watched dirs (generated ones included, by size and mtime), plus the run arguments
/// (dart-defines are compiled in).
/// Saved next to a cached binary; when it still matches, the binary already runs today's Dart and
/// the post-launch restart (which would ask an app's login again) is skipped.
pub fn dart(repo: &Path, dirs: &[PathBuf], args: &[String]) -> String {
    let mut files = Vec::new();
    for d in dirs {
        walk_dart(d, &mut files);
    }
    files.sort();
    let mut h = Sha256::new();
    for a in args {
        h.update(a.as_bytes());
        h.update([0]);
    }
    // Size and modification time, not contents: ~14,000 files in well under a second. A checkout
    // that rewrites a file with the same contents only costs one extra restart, never a stale app.
    for f in &files {
        h.update(f.strip_prefix(repo).unwrap_or(f).to_string_lossy().as_bytes());
        if let Ok(m) = fs::metadata(f) {
            let mtime = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
            h.update(m.len().to_le_bytes());
            h.update(mtime.map(|d| d.as_nanos()).unwrap_or(0).to_le_bytes());
        }
        h.update([0]);
    }
    hex(&h.finalize())[..16].to_string()
}

pub fn walk_dart(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            let name = e.file_name();
            if !matches!(
                name.to_str(),
                Some(".dart_tool" | "build" | ".git" | "ios" | "android")
            ) {
                walk_dart(&p, out);
            }
        } else if ft.is_file() && p.extension().is_some_and(|x| x == "dart") {
            out.push(p);
        }
    }
}

#[cfg(test)]
mod dart_tests {
    use super::*;

    #[test]
    fn dart_hash_follows_content_and_args() {
        let d = tempfile::tempdir().unwrap();
        let lib = d.path().join("lib");
        fs::create_dir_all(&lib).unwrap();
        fs::write(lib.join("a.dart"), "void main() {}").unwrap();
        let dirs = vec![lib.clone()];
        let a = dart(d.path(), &dirs, &[]);
        assert_eq!(dart(d.path(), &dirs, &[]), a);
        assert_ne!(dart(d.path(), &dirs, &["--dart-define=X=1".into()]), a);
        fs::write(lib.join("a.dart"), "void main() { /* longer */ }").unwrap();
        assert_ne!(dart(d.path(), &dirs, &[]), a);
        fs::write(lib.join("b.dart"), "").unwrap();
        assert_ne!(dart(d.path(), &dirs, &[]), a);
    }
}
