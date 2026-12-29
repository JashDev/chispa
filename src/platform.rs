//! What differs between an iOS simulator, a physical iPhone and Android (emulator or device): how
//! the device is found, which native folder counts, where Flutter leaves the binary, and how the
//! device is prepared before launch.

use crate::config::Config;
use crate::paths::on_path;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Platform {
    /// iOS simulator.
    Simulator,
    /// Physical iPhone: same `ios/`, but a different binary (device arm64, signed).
    Iphone,
    Android,
}

impl Platform {
    pub fn name(self) -> &'static str {
        match self {
            Platform::Simulator => "ios",
            Platform::Iphone => "iphone",
            Platform::Android => "android",
        }
    }

    /// The native folder of this platform: touching the other one doesn't invalidate its binary.
    pub fn native_dir(self) -> &'static str {
        match self {
            Platform::Simulator | Platform::Iphone => "ios",
            Platform::Android => "android",
        }
    }

    /// Extension of what `flutter run --use-application-binary` accepts.
    pub fn extension(self) -> &'static str {
        match self {
            Platform::Simulator | Platform::Iphone => "app",
            Platform::Android => "apk",
        }
    }

    /// The binary the last debug build left behind.
    pub fn built(self, repo: &Path, flavor: Option<&str>) -> Option<PathBuf> {
        let newest = |dir: PathBuf, ext: &str| {
            std::fs::read_dir(dir)
                .ok()?
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|e| e == ext))
                .max_by_key(|p| p.metadata().and_then(|m| m.modified()).ok())
        };
        match self {
            Platform::Simulator => newest(repo.join("build/ios/iphonesimulator"), "app"),
            Platform::Iphone => newest(repo.join("build/ios/iphoneos"), "app"),
            Platform::Android => {
                let name = match flavor {
                    Some(f) => format!("app-{f}-debug.apk"),
                    None => "app-debug.apk".into(),
                };
                Some(repo.join("build/app/outputs/flutter-apk").join(name)).filter(|p| p.is_file())
            }
        }
    }

    /// Before launch: location (some apps block without it) and port forwarding.
    pub fn prepare(self, device: &str, cfg: &Config) {
        let loc = cfg.location.map(|[lat, lng]| (lat.to_string(), lng.to_string()));
        match self {
            Platform::Simulator => {
                if let Some(b) = &cfg.bundle_id {
                    let _ = Command::new("xcrun")
                        .args(["simctl", "privacy", device, "grant", "location", b])
                        .output();
                }
                if let Some((lat, lng)) = &loc {
                    let _ = Command::new("xcrun")
                        .args(["simctl", "location", device, "set", &format!("{lat},{lng}")])
                        .output();
                }
            }
            Platform::Iphone => {
                // Servers on the phone bind its own loopback: only a USB tunnel reaches them.
                for port in &cfg.forward_ports {
                    if on_path("iproxy") {
                        let p = port.to_string();
                        let _ = Command::new("iproxy").args([&p, &p, "-u", device]).spawn();
                        println!("🔌 iproxy {port} → the iPhone's port {port} on localhost");
                    } else {
                        println!(
                            "ℹ️  port {port} on the iPhone is unreachable without iproxy (brew install libimobiledevice)"
                        );
                    }
                }
            }
            Platform::Android => {
                if let (true, Some((lat, lng))) = (device.starts_with("emulator-"), &loc) {
                    let _ = adb(device, &["emu", "geo", "fix", lng, lat]);
                }
                for port in &cfg.forward_ports {
                    let p = format!("tcp:{port}");
                    let _ = adb(device, &["forward", &p, &p]);
                }
                self.grant(device, cfg);
            }
        }
    }

    /// On Android a permission can only be granted once the app is installed: repeated after launch.
    pub fn grant(self, device: &str, cfg: &Config) {
        if let (Platform::Android, Some(b), Some(_)) = (self, &cfg.bundle_id, cfg.location) {
            for p in ["ACCESS_FINE_LOCATION", "ACCESS_COARSE_LOCATION"] {
                let _ = adb(
                    device,
                    &["shell", "pm", "grant", b, &format!("android.permission.{p}")],
                );
            }
        }
    }
}

fn adb(device: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(adb_bin())
        .arg("-s")
        .arg(device)
        .args(args)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn adb_bin() -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    let candidates = [
        std::env::var("ANDROID_HOME").ok(),
        std::env::var("ANDROID_SDK_ROOT").ok(),
        Some(format!("{home}/Library/Android/sdk")),
        Some(format!("{home}/Android/Sdk")),
    ];
    candidates
        .into_iter()
        .flatten()
        .map(|sdk| format!("{sdk}/platform-tools/adb"))
        .find(|p| Path::new(p).is_file())
        .unwrap_or_else(|| "adb".into())
}

/// Ready Android devices (`adb devices`).
pub fn androids() -> Vec<String> {
    let Ok(out) = Command::new(adb_bin()).arg("devices").output() else {
        return vec![];
    };
    parse_adb_devices(&String::from_utf8_lossy(&out.stdout))
}

fn parse_adb_devices(text: &str) -> Vec<String> {
    text.lines()
        .skip(1)
        .filter_map(|l| {
            l.split_once('\t')
                .filter(|(_, s)| *s == "device")
                .map(|(id, _)| id.to_string())
        })
        .collect()
}

/// Booted iOS simulators (macOS only).
pub fn booted_simulators() -> Vec<String> {
    let Ok(out) = Command::new("xcrun")
        .args(["simctl", "list", "devices", "booted", "-j"])
        .output()
    else {
        return vec![];
    };
    let v: Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
    v["devices"]
        .as_object()
        .into_iter()
        .flat_map(|o| o.values())
        .flat_map(|l| l.as_array().into_iter().flatten())
        .filter(|d| d["state"] == "Booted")
        .filter_map(|d| d["udid"].as_str().map(String::from))
        .collect()
}

/// Paired and reachable physical iPhones (cable or network), from `devicectl` (macOS only).
pub fn iphones() -> Vec<String> {
    let tmp = std::env::temp_dir().join(format!("chispa-devicectl-{}.json", std::process::id()));
    let ok = Command::new("xcrun")
        .args(["devicectl", "list", "devices", "--json-output"])
        .arg(&tmp)
        .output()
        .is_ok_and(|o| o.status.success());
    let v: Value = if ok {
        std::fs::read(&tmp)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    } else {
        Value::Null
    };
    let _ = std::fs::remove_file(&tmp);
    v["result"]["devices"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|d| d["hardwareProperties"]["reality"] == "physical")
        .filter(|d| d["hardwareProperties"]["platform"] == "iOS")
        .filter(|d| d["connectionProperties"]["tunnelState"] != "unavailable")
        .filter_map(|d| d["hardwareProperties"]["udid"].as_str().map(String::from))
        .collect()
}

/// What the command line asked for.
#[derive(Clone, Copy, PartialEq)]
pub enum Want {
    Any,
    Android,
    Iphone,
}

/// Resolves device and platform and takes the device for this session: explicit `-d` (fails if
/// another live session holds it), `--android`/`--iphone`, else a free booted simulator, then a
/// free Android device, then a free iPhone. When every booted simulator is taken, it boots a
/// shut-down one, so parallel agents each get their own.
pub fn resolve(
    device: Option<String>,
    want: Want,
) -> Result<(String, Platform, crate::devices::Lock), String> {
    use crate::devices::{boot_free_simulator, holder, try_lock};
    let androids = androids();
    if let Some(d) = device {
        let p = if androids.contains(&d) {
            Platform::Android
        } else if iphones().contains(&d) {
            Platform::Iphone
        } else {
            Platform::Simulator
        };
        let lock = try_lock(&d).ok_or_else(|| {
            format!(
                "{d} is in use by another chispa session (pid {})",
                holder(&d).unwrap_or(0)
            )
        })?;
        return Ok((d, p, lock));
    }
    let mut busy = false;
    if want == Want::Any {
        for d in booted_simulators() {
            match try_lock(&d) {
                Some(l) => return Ok((d, Platform::Simulator, l)),
                None => busy = true,
            }
        }
    }
    if want != Want::Iphone {
        for d in androids {
            match try_lock(&d) {
                Some(l) => return Ok((d, Platform::Android, l)),
                None => busy = true,
            }
        }
    }
    if want != Want::Android {
        for d in iphones() {
            match try_lock(&d) {
                Some(l) => return Ok((d, Platform::Iphone, l)),
                None => busy = true,
            }
        }
    }
    if want == Want::Any
        && let Some(d) = boot_free_simulator()
    {
        crate::say!("📱 every booted device is taken: booted simulator {d}");
        let lock = try_lock(&d).ok_or("could not take the simulator just booted")?;
        return Ok((d, Platform::Simulator, lock));
    }
    Err(match (want, busy) {
        (_, true) => "every device is taken by other chispa sessions; boot another or pass -d <id>".into(),
        (Want::Iphone, _) => "no reachable iPhone: plug it in, unlocked, and accept «Trust»".into(),
        (Want::Android, _) => "no Android device in `adb devices`".into(),
        (Want::Any, _) => "no booted iOS simulator, Android device or iPhone; pass -d <id>".into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adb_devices_only_ready_ones() {
        let t = "List of devices attached\nemulator-5554\tdevice\nR58M\tunauthorized\n\n";
        assert_eq!(parse_adb_devices(t), vec!["emulator-5554".to_string()]);
    }

    #[test]
    fn android_binary_follows_flavor() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("build/app/outputs/flutter-apk");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("app-dev-debug.apk"), "").unwrap();
        std::fs::write(dir.join("app-debug.apk"), "").unwrap();
        assert!(
            Platform::Android
                .built(d.path(), Some("dev"))
                .unwrap()
                .ends_with("app-dev-debug.apk")
        );
        assert!(
            Platform::Android
                .built(d.path(), None)
                .unwrap()
                .ends_with("app-debug.apk")
        );
        assert!(Platform::Android.built(d.path(), Some("prod")).is_none());
    }
}
