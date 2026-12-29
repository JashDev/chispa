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
cargo install --git https://github.com/JashDev/chispa
```

Requirements: Flutter (or [fvm](https://fvm.app), picked automatically when the repo has
`.fvmrc`), Xcode for iOS, the Android SDK for Android. macOS and Linux.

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
- A branch switch is automatic, not faster: regenerating many files costs what it costs.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT)
at your option.
