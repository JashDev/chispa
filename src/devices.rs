//! One device per session: several agents (or clones) running chispa at once must not share a
//! simulator. A lock file per device holds the owner's pid; a dead owner's lock is taken over.

use crate::paths;
use std::path::PathBuf;
use std::process::Command;

pub struct Lock {
    file: PathBuf,
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.file);
    }
}

impl Lock {
    pub fn path(&self) -> PathBuf {
        self.file.clone()
    }
}

fn lock_file(id: &str) -> PathBuf {
    let dir = paths::cache_base().join("devices");
    let _ = std::fs::create_dir_all(&dir);
    dir.join(format!("{}.lock", id.replace(['/', ':'], "_")))
}

fn alive(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Who holds the device, if anyone still alive does.
pub fn holder(id: &str) -> Option<u32> {
    let pid: u32 = std::fs::read_to_string(lock_file(id)).ok()?.trim().parse().ok()?;
    (pid != std::process::id() && alive(pid)).then_some(pid)
}

/// Takes the device for this process, unless another live process holds it.
pub fn try_lock(id: &str) -> Option<Lock> {
    if holder(id).is_some() {
        return None;
    }
    let file = lock_file(id);
    std::fs::write(&file, std::process::id().to_string()).ok()?;
    Some(Lock { file })
}

/// Boots a shut-down iPhone simulator (headless) and returns its id.
pub fn boot_free_simulator() -> Option<String> {
    let out = Command::new("xcrun")
        .args(["simctl", "list", "devices", "available", "-j"])
        .output()
        .ok()?;
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    let mut candidates: Vec<(String, String)> = v["devices"]
        .as_object()?
        .iter()
        .filter(|(runtime, _)| runtime.contains("iOS"))
        .flat_map(|(runtime, list)| {
            list.as_array().into_iter().flatten().filter_map(move |d| {
                let ok =
                    d["state"] == "Shutdown" && d["name"].as_str().is_some_and(|n| n.starts_with("iPhone"));
                ok.then(|| {
                    (
                        runtime.clone(),
                        d["udid"].as_str().unwrap_or_default().to_string(),
                    )
                })
            })
        })
        .collect();
    // Newest runtime first.
    candidates.sort_by(|a, b| b.0.cmp(&a.0));
    let (_, udid) = candidates.into_iter().find(|(_, u)| holder(u).is_none())?;
    Command::new("xcrun")
        .args(["simctl", "boot", &udid])
        .status()
        .ok()?
        .success()
        .then_some(udid)
}
