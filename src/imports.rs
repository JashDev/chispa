//! The Dart import graph of a project: which files each file imports, so a change can be traced
//! to the test files that (transitively) depend on it.
//!
//! Follows `import`, `export` and `part` with relative URIs, `package:` URIs of the root package
//! and of path dependencies (from `.dart_tool/package_config.json`). Hosted packages are not
//! followed: they change only with `pubspec.lock`, which invalidates every test anyway.

use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

pub struct Graph {
    /// For each file, the files that import it.
    pub importers: HashMap<PathBuf, Vec<PathBuf>>,
    /// Every Dart file seen.
    pub files: Vec<PathBuf>,
}

/// `package:<name>/` → absolute `lib/` dir, for the root package and path dependencies.
fn package_roots(repo: &Path) -> HashMap<String, PathBuf> {
    let mut roots = HashMap::new();
    let cfg = repo.join(".dart_tool/package_config.json");
    let Some(v) = fs::read(&cfg)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
    else {
        return roots;
    };
    for p in v["packages"].as_array().into_iter().flatten() {
        let (Some(name), Some(root)) = (p["name"].as_str(), p["rootUri"].as_str()) else {
            continue;
        };
        if root.starts_with("file:") {
            continue; // hosted or SDK packages: absolute file: URIs, not part of the project
        }
        let pkg_uri = p["packageUri"].as_str().unwrap_or("lib/");
        let dir = normalize(&repo.join(".dart_tool").join(root).join(pkg_uri));
        if dir.starts_with(repo) {
            roots.insert(name.to_string(), dir);
        }
    }
    roots
}

/// Lexical normalization (`a/b/../c` → `a/c`), no filesystem access.
pub fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// The URIs in `import`/`export`/`part` directives (not `part of`).
pub fn directives(src: &str) -> Vec<String> {
    let mut v = Vec::new();
    for line in src.lines() {
        let t = line.trim_start();
        let rest = ["import ", "export ", "part "]
            .iter()
            .find_map(|k| t.strip_prefix(k));
        let Some(rest) = rest else { continue };
        if rest.starts_with("of ") {
            continue;
        }
        let rest = rest.trim_start();
        let Some(q) = rest.chars().next().filter(|c| *c == '\'' || *c == '"') else {
            continue;
        };
        if let Some(end) = rest[1..].find(q) {
            v.push(rest[1..1 + end].to_string());
        }
    }
    v
}

pub fn dart_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let Ok(ft) = e.file_type() else { continue };
        let name = e.file_name();
        let name = name.to_string_lossy();
        if ft.is_dir() {
            if !name.starts_with('.')
                && !matches!(name.as_ref(), "build" | "ios" | "android" | "node_modules")
            {
                dart_files(&p, out);
            }
        } else if ft.is_file() && name.ends_with(".dart") {
            out.push(p);
        }
    }
}

/// Builds the graph over `dirs` (absolute).
pub fn build(repo: &Path, dirs: &[PathBuf]) -> Graph {
    let roots = package_roots(repo);
    let mut files = Vec::new();
    for d in dirs {
        dart_files(d, &mut files);
    }
    let known: HashSet<PathBuf> = files.iter().cloned().collect();
    let mut importers: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
    for f in &files {
        let Ok(src) = fs::read_to_string(f) else { continue };
        for uri in directives(&src) {
            let target = if let Some(rest) = uri.strip_prefix("package:") {
                let Some((pkg, path)) = rest.split_once('/') else {
                    continue;
                };
                let Some(root) = roots.get(pkg) else { continue };
                root.join(path)
            } else if uri.contains(':') {
                continue; // dart:, other schemes
            } else {
                normalize(&f.parent().unwrap_or(repo).join(&uri))
            };
            if known.contains(&target) {
                importers.entry(target).or_default().push(f.clone());
            }
        }
    }
    Graph { importers, files }
}

impl Graph {
    /// Every file that depends on any of `changed` (including them).
    pub fn dependents(&self, changed: &[PathBuf]) -> HashSet<PathBuf> {
        let mut seen: HashSet<PathBuf> = changed.iter().cloned().collect();
        let mut stack: Vec<PathBuf> = changed.to_vec();
        while let Some(x) = stack.pop() {
            for y in self.importers.get(&x).into_iter().flatten() {
                if seen.insert(y.clone()) {
                    stack.push(y.clone());
                }
            }
        }
        seen
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directives_skip_part_of_and_schemes_are_kept_for_filtering() {
        let src = "library x;\nimport 'a.dart';\nexport \"b/c.dart\" show C;\npart 'x.g.dart';\npart of 'y.dart';\nimport 'package:p/q.dart' as q;\n// import 'nope.dart';\n";
        assert_eq!(
            directives(src),
            vec!["a.dart", "b/c.dart", "x.g.dart", "package:p/q.dart"]
        );
    }

    #[test]
    fn dependents_follow_relative_and_package_imports() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        fs::create_dir_all(r.join("lib/src")).unwrap();
        fs::create_dir_all(r.join("test")).unwrap();
        fs::create_dir_all(r.join(".dart_tool")).unwrap();
        fs::write(
            r.join(".dart_tool/package_config.json"),
            r#"{"packages":[{"name":"app","rootUri":"../","packageUri":"lib/"}]}"#,
        )
        .unwrap();
        fs::write(r.join("lib/src/core.dart"), "class Core {}").unwrap();
        fs::write(r.join("lib/feature.dart"), "import 'src/core.dart';").unwrap();
        fs::write(r.join("lib/other.dart"), "class Other {}").unwrap();
        fs::write(
            r.join("test/feature_test.dart"),
            "import 'package:app/feature.dart';",
        )
        .unwrap();
        fs::write(r.join("test/other_test.dart"), "import 'package:app/other.dart';").unwrap();
        let g = build(r, &[r.join("lib"), r.join("test")]);
        let dep = g.dependents(&[r.join("lib/src/core.dart")]);
        assert!(dep.contains(&r.join("test/feature_test.dart")));
        assert!(!dep.contains(&r.join("test/other_test.dart")));
    }
}
