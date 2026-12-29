//! Which `flutter` and `dart` to run.

use crate::config::Config;
use crate::paths::on_path;
use std::path::Path;
use std::process::Command;

fn pick(repo: &Path, cfg_override: &Option<Vec<String>>, name: &str) -> Vec<String> {
    if let Some(cmd) = cfg_override.as_ref().filter(|c| !c.is_empty()) {
        return cmd.clone();
    }
    if repo.join(".fvmrc").is_file() && on_path("fvm") {
        return vec!["fvm".into(), name.into()];
    }
    vec![name.into()]
}

pub fn flutter(repo: &Path, cfg: &Config) -> Command {
    command(pick(repo, &cfg.flutter, "flutter"))
}

pub fn dart(repo: &Path, cfg: &Config) -> Command {
    command(pick(repo, &cfg.dart, "dart"))
}

fn command(v: Vec<String>) -> Command {
    let mut c = Command::new(&v[0]);
    c.args(&v[1..]);
    c
}
