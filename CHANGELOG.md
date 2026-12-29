# Changelog

## 0.3.1

- `chispa check` no longer needs a previous run: without one on the branch (or with `--base [ref]`)
  it compares with the base branch (`origin/main`, `main`, ... or `base_branch`): what the branch
  changed since the merge base plus uncommitted and untracked files, traced to their tests. The base
  is trusted to be green; a changed `pubspec.lock`, test config or test fixture runs everything.
- Test shards by memory, like repos that shard by hand (>= 30 GB: 6, >= 22 GB: 4, >= 14 GB: 2,
  less: 1); `test_shards` forces a number.
- Compile cache: an empty test build dir (a new shard, a fresh clone) is seeded with a compiled
  kernel of the project (another shard, `build/test_cache`, or the copy chispa keeps in its cache
  for every clone), so it compiles incrementally instead of from zero (minutes on a large app).

## 0.3.0

Built for coding agents.

- `--json` on every command: one JSON object on stdout.
- `chispa up` / `down`: the app session in the background, logging to the cache; `up` returns once
  the app is up, with device and launch time. `chispa status` and `chispa logs --since <cursor>`
  (a buffer of the last 5,000 lines, including flutter's stderr).
- `chispa apply`: after a batch of edits, finds what changed by content, waits for `build_runner`
  when needed, picks hot reload or restart, and reports compile errors and the analyzer's
  diagnostics of the changed files.
- `chispa mcp`: an MCP server with `chispa_up`, `chispa_apply`, `chispa_check`, `chispa_logs`,
  `chispa_status`, `chispa_restart`, `chispa_down`.
- Cached binaries are shared by every clone of a project (`<cache>/apps`), saved atomically, 6 per
  platform. The native fingerprint now includes the `flutter run` arguments (a flavor change used to
  reuse the wrong binary).
- One device per session (lock files); when every booted simulator is taken, a free one is booted.
- `chispa check`: test state per branch; `--changed` / `--also-tests` / `--require-config` for a
  caller's gate (scoped mode).

## 0.2.0

- `chispa check`: the repo's guardrails (`check_commands`), a warm analyzer and only the affected
  tests, with one summary.
  - Warm analyzer: a background daemon keeps `dart language-server` alive per checkout; after an
    edit the whole project is re-analyzed in ~0.4–1.5 s instead of a cold `dart analyze` (~100 s on
    a 14,000-file app). Same diagnostics as `dart analyze`. `analyze_fatal` sets the failing level.
  - Affected tests: an import graph (relative, root and path-dependency `package:` imports) traces
    files changed since the last run to the test files that depend on them; those plus the ones
    that failed last time run through one generated entry (`.dart_tool/chispa/affected.dart`), with
    the test dir's `flutter_test_config.dart` applied. Changes are size+mtime, confirmed by content.
    `test_full_command` delegates full runs to the repo's own runner.
- `chispa check --stop` stops the analyzer daemon; it also exits after 3 idle hours.

## 0.1.4

- When a cached binary has older Dart code, the app now launches paused (`--start-paused`); chispa
  unsets the VM's pause-on-start flag over the VM service and restarts, so the first code that runs
  is today's. Before, the old version ran for a moment and an app's login screen showed twice.

## 0.1.3

- Ctrl-C no longer hangs: `flutter run` runs in its own process group, the stop request waits 3 s at
  most, and everything left in the group is killed (before, a `flutter run` already killed by the
  terminal's SIGINT left chispa waiting 180 s for an answer, and its Dart workers orphaned). A second
  Ctrl-C quits at once.

## 0.1.2

- The post-launch restart over a cached binary only happens when the Dart side changed since the
  binary was built (a size+mtime hash of the watched `.dart` files and the run arguments, ~0.25 s
  on 14,000 files). Before, it always ran, and an app with a login screen asked for it twice. When
  it does run, chispa says so up front and prints a ✅ line when the app is ready.
- `chispa fingerprint` also shows the Dart hash and whether the next launch will restart.

## 0.1.1

- Ctrl-C (and SIGTERM/SIGHUP) now stops the `build_runner watch` processes and the app session; before, the watch survived in its own process group and blocked later `build_runner` runs.

## 0.1.0

- `chispa run`: live `flutter run --machine` session, native fingerprint per platform and cached
  binaries (iOS simulator, Android, physical iPhone untested).
- Reload/restart classifier that ignores comments and strings.
- `build_runner watch` per package, awaited before reloading; relaunched on branch switches.
- `chispa.toml` or per-repo user config; fvm detected from `.fvmrc`.
- `reload`, `restart`, `status`, `stop`, `fingerprint`, `adopt`, `log`, `init`, `config`.
