//! Where things live: the Flutter repo root and chispa's cache (outside the repo).

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// Walks up from the current directory to the first `pubspec.yaml`.
pub fn repo_root() -> Result<PathBuf, String> {
    let mut dir = std::env::current_dir().map_err(|e| e.to_string())?;
    loop {
        if dir.join("pubspec.yaml").is_file() {
            return Ok(dir);
        }
        if !dir.pop() {
            return Err("no pubspec.yaml found walking up from here".into());
        }
    }
}

/// One cache per checkout: `<cache>/chispa/<8 hex of the repo path>`.
pub fn cache_dir(repo: &Path) -> PathBuf {
    let key = hex(&Sha256::digest(repo.to_string_lossy().as_bytes()))[..8].to_string();
    let dir = cache_base().join(key);
    let _ = std::fs::create_dir_all(&dir);
    dir
}

pub fn cache_base() -> PathBuf {
    let home = PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/tmp".into()));
    if cfg!(target_os = "macos") {
        home.join("Library/Caches/chispa")
    } else {
        std::env::var("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| home.join(".cache"))
            .join("chispa")
    }
}

pub fn socket(repo: &Path) -> PathBuf {
    cache_dir(repo).join("ctl.sock")
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Whether `program` is on PATH.
pub fn on_path(program: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(program).is_file()))
}

/// Copies a file or directory into `dest_dir`, cloning blocks where the filesystem can (APFS
/// `cp -c`, Btrfs/XFS `--reflink`), so a 500 MB app costs no extra space.
pub fn clone_into(src: &Path, dest_dir: &Path) -> bool {
    let run = |args: &[&str]| {
        std::process::Command::new("cp")
            .args(args)
            .arg(src)
            .arg(dest_dir)
            .status()
            .is_ok_and(|s| s.success())
    };
    if cfg!(target_os = "macos") {
        run(&["-cR"]) || run(&["-R"])
    } else {
        run(&["-R", "--reflink=auto"]) || run(&["-R"])
    }
}

/// Stops a child that leads its own process group, and everything in that group: SIGTERM, up to
/// `grace` for it to exit, then SIGKILL to whatever is left (tools like `flutter run` leave worker
/// processes behind when they die abruptly).
pub fn kill_group(child: &mut std::process::Child, grace: std::time::Duration) {
    let group = format!("-{}", child.id());
    let signal = |sig: &str| {
        let _ = std::process::Command::new("kill")
            .args([sig, &group])
            .stderr(std::process::Stdio::null())
            .status();
    };
    signal("-TERM");
    let t = std::time::Instant::now();
    while t.elapsed() < grace {
        if let Ok(Some(_)) = child.try_wait() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    signal("-KILL");
    let _ = child.wait();
}
