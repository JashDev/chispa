# Changelog

## 0.1.1

- Ctrl-C (and SIGTERM/SIGHUP) now stops the `build_runner watch` processes and the app session; before, the watch survived in its own process group and blocked later `build_runner` runs.

## 0.1.0

- `chispa run`: live `flutter run --machine` session, native fingerprint per platform and cached
  binaries (iOS simulator, Android, physical iPhone untested).
- Reload/restart classifier that ignores comments and strings.
- `build_runner watch` per package, awaited before reloading; relaunched on branch switches.
- `chispa.toml` or per-repo user config; fvm detected from `.fvmrc`.
- `reload`, `restart`, `status`, `stop`, `fingerprint`, `adopt`, `log`, `init`, `config`.
