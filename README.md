# chispa

A hot debug loop for Flutter apps. chispa keeps a `flutter run` session alive, skips the native
build when nothing native changed, regenerates code as you save, and picks hot reload or hot
restart for you.

> *chispa* is Spanish for *spark*.

## Why

The slow part of a Flutter debug cycle is rarely Dart. It is Xcode or Gradle rebuilding a binary
whose native code did not change, a one-shot `build_runner build` paying its full startup for a
one-line edit, and the hot reload that compiles, says nothing, and keeps running the old code (a
new enum value, a new static field).

Measured on a large production app (~14,000 Dart files, iOS simulator):

| Step | Plain Flutter | chispa |
|---|---|---|
| Relaunch the app, native unchanged | 294 s | **18 s** |
| Relaunch on an Android emulator | 89 s | **25 s** |
| Edit a Riverpod provider and see it running | 34 s generate + reload | **~7 s** |
| Edit a widget | manual reload | **~1 s**, automatic |
| Switch branches | generate + manual restart | automatic |

## For agents

chispa is built to be driven by coding agents as much as by people. An agent edits a batch of files
and then asks once, instead of a reload per save; every command answers with one JSON object.

```bash
chispa up --json        # start the app in the background on a free device; returns when it is up
chispa apply --json     # after a batch of edits: generate, reload or restart, report
chispa logs --since 42 --json
chispa check --json     # guardrails, warm analyzer, affected tests
chispa down --json
```

`chispa apply` answers, for example:

```json
{"applied": false, "step": "restart", "files": ["lib/main.dart"],
 "app_errors": ["lib/main.dart:13:34: Error: Expected ';' after this."],
 "diagnostics": [{"severity": "error", "file": "lib/main.dart", "line": 13, "message": "Expected to find ';'."}],
 "generator": {"waited_secs": 5.8, "ok": true}, "total_secs": 8.2}
```

- **What changed** is found by content since the last apply (or the launch), so the agent does not
  list files. Files with generated parts wait for chispa's `build_runner watch` first.
- **Diagnostics** of the changed files come from the warm analyzer when it is running (`chispa check`
  starts it).
- **MCP server**: `chispa mcp` exposes `chispa_up`, `chispa_apply`, `chispa_check`, `chispa_logs`,
  `chispa_status`, `chispa_restart` and `chispa_down`, each taking an optional `repo`. For Claude Code:

  ```bash
  claude mcp add chispa -- chispa mcp
  ```
- **Many agents, many clones.** Each session takes its device (a lock per device); when every booted
  simulator is taken, chispa boots a free one. Cached native binaries are shared by every clone and
  worktree with the same native fingerprint, so a new clone launches without building.
- **Test state per branch**: `chispa check` compares each branch against its own last run.

Measured on a 14,000-file app: `up` with a cached binary ~22 s; `apply` after editing a Riverpod
provider ~7 s (code generation ~6 s of it); a compile error comes back with file, line and column.

## `chispa check`

A fast check for the development loop: the repo's own guardrails, a warm analyzer and only the tests
that can see your change. The repo's full gate (CI, a pre-push hook) stays what it is.

| Measured on the same 14,000-file app | Full gate | `chispa check` |
|---|---|---|
| Static analysis after an edit | ~100–130 s (`dart analyze`) | **~0.4–1.5 s** (warm analyzer) |
| Tests after editing an isolated file | ~190 s (all) | **~20 s** (2 test files) |
| Tests after editing a file most of the app depends on | ~190 s | ~160 s (1,400 of 4,520 files) |
| Nothing changed | ~200 s | **~6 s** |
| Everything affected | ~205 s | ~215 s (delegated to the repo runner) |

- **Warm analyzer.** The first `chispa check` starts a background daemon with `dart language-server`
  (the analysis server IDEs use). It watches the files itself; later checks get the up-to-date
  diagnostics in about a second. `chispa check --stop` stops it; it exits after 3 idle hours. It
  uses as much memory as an IDE's analyzer.
- **Affected tests.** chispa follows `import`/`export`/`part` (relative, the app's own `package:`
  imports and path dependencies) from the files that changed since the last run to the test files
  that depend on them, and reruns those plus whatever failed last time, in one generated entry
  (`.dart_tool/chispa/affected.dart`) so they compile once. Aggregator test files (that only import
  other tests) are skipped. A change to `pubspec.lock`, `pubspec.yaml`, a `flutter_test_config.dart`
  or a non-Dart file under `test/` reruns everything.
- **No previous run needed.** Without one on the branch, chispa compares with the base branch
  (`origin/main`, then `main`, ... or `base_branch`): what the branch changed plus uncommitted
  files. `--base [ref]` forces it.
- **Compile cache.** `flutter test` compiles everything the tests import; the first run in a build
  dir compiles from zero. chispa seeds empty ones (new shards, fresh clones) with a compiled kernel
  of the project and keeps one in its cache for every clone.
- **Shards by memory**: 6 / 4 / 2 / 1 for >= 30 / 22 / 14 GB / less; `test_shards` forces a number.
- `--all` runs every test, `--no-tests` / `--no-analyze` skip a part.


### Scoped check, for a gate that already ran the full suite

`chispa check --changed <list> [--also-tests <list>] [--require-config]` checks only what changed
since the caller's own reference point (for example, its last full `make check`): the guardrails,
the analyzer, the tests that depend on the files in `<list>` and the test files in `--also-tests`
(the ones that were red there). The lists hold repo-relative paths, one per line, and must be
existing `.dart` files. The saved state is neither read nor written.

The last line is the answer: `chispa-check: green` (exit 0) or `chispa-check: red` (exit 1). When
it cannot answer (no config with `--require-config`, a non-Dart or deleted file in the list, the
analyzer failed to start) it prints `chispa-check: cannot` and exits 3, so the caller runs its full
gate instead.

## How it works

1. **Native fingerprint.** A hash of the platform folder (`ios/` or `android/`, honoring
   `.gitignore`), `pubspec.lock`, `.fvmrc` and any extra file you list. If a binary was built for
   that fingerprint, chispa reinstalls it with `flutter run --use-application-binary` and does a hot
   restart so today's Dart code runs on it, only if the Dart files changed since the binary was built.
   In that case the app launches paused and the restart is the first thing that runs, so the old
   version never shows up. Otherwise it runs a full build and caches the binary, cloned (APFS/reflink)
   so it costs no extra disk. It keeps the last 3 per platform.
2. **A live session.** One `flutter run --machine`, driven over JSON-RPC. Other terminals or agents
   use `chispa reload | restart | status | stop` through a Unix socket.
3. **Reload or restart.** On save, chispa compares the file with its previous version, ignoring
   comments and strings. A new enum value, a static field, a top-level variable or `main` get a
   hot restart; anything else a hot reload. A rejected reload falls back to a restart.
4. **Hot code generation.** Its own `build_runner watch` per package. When a saved file has a
   generated `part`, chispa waits for the regeneration, then reloads. `build_runner watch` ignores
   `git checkout`, so when `HEAD` moves chispa relaunches it (with `pub get` and `build_runner
   clean` if `pubspec.lock` changed) and restarts the app when it is done.
5. **Device preparation.** Optional location and permission for simulators and emulators, and
   port forwarding (`adb forward`, or `iproxy` on a physical iPhone).
6. **Measurement.** Every cycle is appended to `cycles.jsonl` in chispa's cache; `chispa log`
   summarizes it.

## Install

```bash
brew install JashDev/tap/chispa                    # macOS and Linux
```

Or download the archive for your platform from [Releases](https://github.com/JashDev/chispa/releases)
(macOS universal, Linux x86_64 and arm64) and put `chispa` on your PATH:

```bash
curl -fsSL https://github.com/JashDev/chispa/releases/download/v0.3.1/chispa-v0.3.1-macos-universal.tar.gz | tar -xz
```

From source: `cargo install --git https://github.com/JashDev/chispa`.

Requirements: Flutter (or [fvm](https://fvm.app), picked automatically when the repo has
`.fvmrc`), Xcode for iOS, the Android SDK for Android. macOS and Linux.

### If you already installed it from the repo

A copy from `cargo install` or a downloaded binary can come before Homebrew's on your PATH and keep
running an old version. To switch:

1. In each project where you use chispa, stop what the old version left running:

   ```bash
   chispa stop                 # the app session
   chispa check --stop         # the background analyzer (0.2.0 and later)
   ```

   "no chispa session running" and "no analyzer running" are fine: there was nothing to stop.
2. Remove the old copy. If you installed it with cargo:

   ```bash
   cargo uninstall chispa
   ```

   Then delete any other copy that `which -a chispa` lists.
3. Install it with Homebrew:

   ```bash
   brew install JashDev/tap/chispa
   ```
4. In a new terminal, check that only Homebrew's copy is left:

   ```bash
   which -a chispa
   chispa --version
   ```

If an agent uses `chispa mcp`, restart its session: the server that is already running is the old
binary.

Your settings (`~/.config/chispa/config.toml` and each repo's `chispa.toml`) stay as they are. The
first `chispa check` takes longer while the analyzer warms up and, coming from a version before
0.3.0, the first launch does a full native build.

## Use

```bash
cd my_flutter_app
chispa run                  # booted iOS simulator; else the first Android device; else an iPhone
chispa run --android        # or --iphone, or -d <device id>
```

Then just edit and save. From another terminal:

```bash
chispa reload | restart | status | stop
chispa log                  # cycles measured so far
chispa fingerprint          # native fingerprint and whether a binary is cached
chispa adopt                # cache the debug binary already in build/ for the current fingerprint
```

`chispa run` options: `-d <id>`, `--android`, `--iphone`, `--rebuild` (ignore the cached binary),
`--no-watch`, `--no-gen` (no `build_runner watch`), `-- <flutter run args>`.

While chispa's generator runs, don't run `build_runner build` yourself: two `build_runner`s on the
same `.dart_tool/build` corrupt it.

## Configuration

Optional. `chispa init` writes a commented `chispa.toml`:

```toml
flutter_args = ["--flavor", "dev", "--dart-define-from-file=config/dev.json"]
bundle_id = "com.example.app.dev"           # to grant location on simulators/emulators
location = [37.7749, -122.4194]            # set before launch
forward_ports = [8080]                      # adb forward / iproxy
fingerprint_extra = ["config/dev.json"]     # extra native inputs
generator_packages = [".", "packages/core"] # packages that run their own build_runner
watch = ["lib", "packages"]
# flutter = ["fvm", "flutter"]

# chispa check
check_commands = ["make lint-custom"]       # the repo's guardrails, run first
analyze_fatal = "info"                      # error | warning (default) | info
test_shards = 4                             # parallel flutter test when many tests are affected
test_full_command = "make test"             # used when every test is affected
```

To configure a repo without adding a file to it, use `~/.config/chispa/config.toml`:

```toml
[projects."/absolute/path/to/repo"]
flutter_args = ["--flavor", "dev"]
```

`chispa config` shows the settings in use and where they came from.

## Limits

- Physical iPhone support (`--iphone`) is implemented but has not been tested on a device yet.
- Windows is not supported (Unix sockets and process groups).
- The reload/restart classifier is a heuristic over changed lines, not a Dart parser. It errs on
  the side of restarting.
- Affected tests follow imports only: a test that reads a file at runtime, or depends on global
  state another test sets, may need `--all`. Only the test dir's root `flutter_test_config.dart` is
  applied to the affected-tests entry.
- A branch switch is automatic, not faster: regenerating many files costs what it costs.

## Releasing

1. Bump `version` in `Cargo.toml` and add a `CHANGELOG.md` entry; push to `main` and wait for CI.
2. `git tag -a vX.Y.Z -m "chispa X.Y.Z" && git push origin vX.Y.Z`: the Release workflow builds the
   binaries and publishes them with `SHA256SUMS`.
3. In [JashDev/homebrew-tap](https://github.com/JashDev/homebrew-tap), update `version`, the URLs and
   the three `sha256` in `Formula/chispa.rb` from `SHA256SUMS`.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT)
at your option.
