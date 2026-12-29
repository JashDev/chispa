//! Per-project settings. Looked up in order:
//!
//! 1. `<repo>/chispa.toml`
//! 2. `[projects."<absolute repo path>"]` in `~/.config/chispa/config.toml` (or `$XDG_CONFIG_HOME`),
//!    for projects whose repo you would rather not touch.
//!
//! With neither, chispa runs plain `flutter run` with Flutter's standard layout.

use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Deserialize, Default, Clone, Debug)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Extra arguments for `flutter run`, e.g. `["--flavor", "dev", "--dart-define=X=1"]`.
    pub flutter_args: Vec<String>,
    /// Flavor used to pick the built `.apk`. Defaults to the `--flavor` in `flutter_args`.
    pub flavor: Option<String>,
    /// App id, used to grant the location permission on simulators and emulators.
    pub bundle_id: Option<String>,
    /// `[latitude, longitude]` set on the simulator or emulator before launching.
    pub location: Option<[f64; 2]>,
    /// Device ports forwarded to the host (`adb forward`, or `iproxy` on a physical iPhone).
    pub forward_ports: Vec<u16>,
    /// Extra files that count as native inputs (a change forces a native rebuild).
    pub fingerprint_extra: Vec<String>,
    /// Run `build_runner watch`. Defaults to true when `pubspec.yaml` mentions `build_runner`.
    pub generator: Option<bool>,
    /// Packages (dirs relative to the repo) that run their own `build_runner`. Default: `["."]`.
    pub generator_packages: Vec<String>,
    /// Directories watched for `.dart` changes. Default: `lib` and `packages`, when present.
    pub watch: Vec<String>,
    /// After each successful generation of the root package, write `command`'s stdout to `file`
    /// with the build's start time as mtime (for repos whose `make generate` skips on a stamp).
    pub generate_stamp: Option<Stamp>,
    /// `chispa check`: commands run first, through `sh -c` (the repo's own guardrails).
    pub check_commands: Vec<String>,
    /// `chispa check`: directories analyzed. Default: `lib` and `test`.
    pub analyze: Vec<String>,
    /// `chispa check`: lowest severity that fails: `error`, `warning` (default, like
    /// `dart analyze`) or `info` (like `dart analyze --fatal-infos`).
    pub analyze_fatal: Option<String>,
    /// `chispa check`: parallel `flutter test` processes when many tests are affected. Default: by
    /// memory (≥ 30 GB: 6 · ≥ 22 GB: 4 · ≥ 14 GB: 2 · less: 1), so each machine uses what it can.
    pub test_shards: Option<usize>,
    /// `chispa check`: the branch to compare with when there is no previous run on this branch (or
    /// with `--base`). Default: the first of `origin/main`, `main`, `origin/master`, `master`.
    pub base_branch: Option<String>,
    /// `chispa check`: when every test is affected, run this (through `sh -c`) instead of chispa's
    /// own runner, e.g. a repo script that shards with a pre-compiled kernel. Exit 0 = all green.
    pub test_full_command: Option<String>,
    /// Override the Flutter command, e.g. `["fvm", "flutter"]`. Default: fvm when the repo has
    /// `.fvmrc` and fvm is installed, else `flutter`.
    pub flutter: Option<Vec<String>>,
    /// Same for `dart`.
    pub dart: Option<Vec<String>>,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct Stamp {
    pub file: String,
    pub command: Vec<String>,
}

#[derive(Deserialize, Default)]
struct UserConfig {
    #[serde(default)]
    projects: HashMap<String, Config>,
}

/// The config and where it came from.
pub fn load(repo: &Path) -> Result<(Config, String), String> {
    let local = repo.join("chispa.toml");
    if local.is_file() {
        let text = std::fs::read_to_string(&local).map_err(|e| e.to_string())?;
        let cfg = toml::from_str(&text).map_err(|e| format!("{}: {e}", local.display()))?;
        return Ok((cfg, local.display().to_string()));
    }
    let user = user_config_file();
    if user.is_file() {
        let text = std::fs::read_to_string(&user).map_err(|e| e.to_string())?;
        let mut uc: UserConfig = toml::from_str(&text).map_err(|e| format!("{}: {e}", user.display()))?;
        if let Some(cfg) = uc.projects.remove(&repo.to_string_lossy().to_string()) {
            return Ok((
                cfg,
                format!("{} [projects.\"{}\"]", user.display(), repo.display()),
            ));
        }
    }
    Ok((Config::default(), "defaults (no chispa.toml)".into()))
}

/// Whether the repo has its own settings (a `chispa.toml` or a `[projects."<repo>"]` table), as
/// opposed to the defaults.
pub fn found(repo: &Path) -> bool {
    load(repo).is_ok_and(|(_, from)| !from.starts_with("defaults"))
}

pub fn user_config_file() -> PathBuf {
    let base = std::env::var("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".config"));
    base.join("chispa/config.toml")
}

impl Config {
    pub fn flavor(&self) -> Option<String> {
        if self.flavor.is_some() {
            return self.flavor.clone();
        }
        let mut it = self.flutter_args.iter();
        while let Some(a) = it.next() {
            if a == "--flavor" {
                return it.next().cloned();
            }
            if let Some(f) = a.strip_prefix("--flavor=") {
                return Some(f.to_string());
            }
        }
        None
    }

    pub fn generator_enabled(&self, repo: &Path) -> bool {
        self.generator.unwrap_or_else(|| {
            std::fs::read_to_string(repo.join("pubspec.yaml")).is_ok_and(|p| p.contains("build_runner"))
        })
    }

    pub fn generator_dirs(&self, repo: &Path) -> Vec<PathBuf> {
        let list = if self.generator_packages.is_empty() {
            vec![".".into()]
        } else {
            self.generator_packages.clone()
        };
        list.iter()
            .map(|p| {
                if p == "." {
                    repo.to_path_buf()
                } else {
                    repo.join(p)
                }
            })
            .collect()
    }

    pub fn analyze_dirs(&self) -> Vec<String> {
        if self.analyze.is_empty() {
            vec!["lib".into(), "test".into()]
        } else {
            self.analyze.clone()
        }
    }

    /// LSP severity at or below which a diagnostic fails the check (1 error, 2 warning, 3 info).
    pub fn fatal_severity(&self) -> u64 {
        match self.analyze_fatal.as_deref() {
            Some("error") => 1,
            Some("info") => 3,
            _ => 2,
        }
    }

    pub fn watch_dirs(&self, repo: &Path) -> Vec<PathBuf> {
        let list = if self.watch.is_empty() {
            vec!["lib".into(), "packages".into()]
        } else {
            self.watch.clone()
        };
        list.iter().map(|d| repo.join(d)).filter(|d| d.is_dir()).collect()
    }
}

pub const TEMPLATE: &str = r#"# chispa.toml — every key is optional.

# Extra arguments for `flutter run`.
# flutter_args = ["--flavor", "dev", "--dart-define-from-file=config/dev.json"]

# App id: lets chispa grant the location permission on simulators/emulators.
# bundle_id = "com.example.app.dev"

# Location set on the simulator/emulator before launch: [latitude, longitude].
# location = [37.7749, -122.4194]

# Device ports forwarded to the host (adb forward / iproxy).
# forward_ports = [8080]

# Extra files that count as native inputs.
# fingerprint_extra = ["config/dev.json"]

# Packages that run their own build_runner (default: ["."]).
# generator_packages = [".", "packages/my_package"]

# Directories watched for .dart changes (default: lib and packages).
# watch = ["lib", "packages"]

# chispa check: the repo's own guardrails, run first.
# check_commands = ["make lint-custom"]
# analyze = ["lib", "test"]
# analyze_fatal = "info"        # error | warning (default) | info
# test_shards = 4                  # default: by memory (≥30 GB 6, ≥22 GB 4, ≥14 GB 2, else 1)
# test_full_command = "make test"   # used when every test is affected
# base_branch = "origin/main"       # compared with when there is no previous run (or --base)

# Command overrides (default: fvm when .fvmrc exists and fvm is installed).
# flutter = ["fvm", "flutter"]
# dart = ["fvm", "dart"]
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flavor_comes_from_args() {
        let c = Config {
            flutter_args: vec!["--flavor".into(), "ci".into()],
            ..Default::default()
        };
        assert_eq!(c.flavor().as_deref(), Some("ci"));
        let c = Config {
            flutter_args: vec!["--flavor=dev".into()],
            ..Default::default()
        };
        assert_eq!(c.flavor().as_deref(), Some("dev"));
        assert_eq!(Config::default().flavor(), None);
    }

    #[test]
    fn template_parses_and_unknown_keys_fail() {
        let c: Config = toml::from_str(TEMPLATE).unwrap();
        assert!(c.flutter_args.is_empty());
        assert!(toml::from_str::<Config>("nope = 1").is_err());
    }

    #[test]
    fn user_config_projects_table() {
        let uc: UserConfig = toml::from_str(
            "[projects.\"/a/b\"]\nflutter_args = [\"--flavor\", \"ci\"]\n[projects.\"/a/b\".generate_stamp]\nfile = \"s\"\ncommand = [\"echo\"]\n",
        )
        .unwrap();
        let c = &uc.projects["/a/b"];
        assert_eq!(c.flavor().as_deref(), Some("ci"));
        assert_eq!(c.generate_stamp.as_ref().unwrap().file, "s");
    }
}
