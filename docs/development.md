# Development

## Toolchains

- Python **3.11+**, standard library only, for `python3 xtask release` metadata, `cargo xtask release publish` and `python3 xtask maintenance acp-catalog`. Run `python3 xtask --help` for the available commands. No Python runtime is bundled with the app.

- Rust and Cargo **1.100.1** for the daemon/CLI, native client (`packages/gui*`, `packages/makepad`), client/protocol/plugin/highlighting SDKs and `xtask` tooling. `Cargo.toml` specifies the minimum Rust version.
- Zig **0.15.2** on every target. `psess-terminal` links Ghostty's VT library, which the vendored `libghostty-vt-sys` build script compiles with `zig build` (`packages/terminal/vendor/VENDORED.md`). Put `zig` on `PATH` or set `ZIG` to the executable; `xtask` build commands stop before compiling when it is missing or outside Ghostty's accepted range (0.15.x, patch 2 or newer). A cold build `git clone`s Ghostty at the pinned commit into Cargo's `OUT_DIR` and lets Zig fetch Ghostty's package dependencies, so it needs network access. Offline, set `GHOSTTY_SOURCE_DIR` to a checkout of that commit and `GHOSTTY_ZIG_SYSTEM_DIR` to a pre-populated Zig package directory (passed to `zig build --system`).
- Go **1.27.5** for native GUI bundles' embedded libtailscale engine; daemon-only builds do not require Go. Put it on `PATH` or set `GO` to its executable. `packages/tailnet/native/go.mod`, `go.sum` and `UPSTREAM.json` pin the toolchain, dependency graph and maintained upstream source; builds reject another Go version and never rewrite the module graph.
- Node, npm, Flutter/Dart and a TypeScript compiler are not PSESS build prerequisites. Separately installed agent CLIs retain their own runtime requirements.
- Linux desktop: `pkg-config` and the X11, Xcursor, GLX/EGL, ALSA and PulseAudio development packages Makepad links (Ubuntu: `libx11-dev libxcursor-dev libglx-dev libgl-dev libegl-dev libasound2-dev libpulse-dev`), and `patchelf`: `build-gui` rewrites the RPATHs of the bundled daemon runtime. Wayland loads `libwayland-client0 libwayland-egl1 libxkbcommon0` at runtime. Native file dialogs use the XDG portal over D-Bus. Packaging adds `dpkg-dev`, `xdg-utils` and the runtime-loaded `libxss1 libsm6 libice6 libfontconfig1`.
  - Wayland sessions prefer native windows, including when XWayland also supplies `DISPLAY`. If the Wayland connection or EGL setup fails before launch, the client can fall back to X11. Use `PSESS_LINUX_BACKEND=wayland` or `PSESS_LINUX_BACKEND=x11` to force one backend. X11 sessions and the Studio stdin loop keep X11. When the compositor does not supply window decorations, Winit’s basic client-side frame supplies window buttons and resizing, without an Adwaita theme or text title.
  - To see Hangul while composing, enable the desktop's input method (Wayland text-input-v3, or an XIM server with preedit callbacks on X11). On X11 start the input method before the client and set `XMODIFIERS` to its server, for example `@im=ibus`. Check `ㅎ → 하 → 한` before committing, then `한글` without duplicated syllables. In the desktop chat composer, press Shift+Enter while the last syllable is marked: it should stay on the first line. Type another syllable and press Enter once to send both lines. Native Wayland shows plain questions instead of embedded X11 WebKit forms.
- macOS: Xcode command-line tools (`clang`, `codesign`, `iconutil`). iOS also needs full Xcode (`actool`, `devicectl`, `simctl`) and `rustup target add aarch64-apple-ios` (plus `aarch64-apple-ios-sim` for simulators). Simulator builds need an Apple-silicon Mac: Ghostty ships no x86_64 simulator library.
- Windows: Visual Studio C++ tools (MSVC linker, `rc.exe`, CRT redistributable); NSIS for installers.
- Android: JDK 17+, the Android SDK (`ANDROID_HOME`), NDK 28.2.13676358 and `rustup target add aarch64-linux-android x86_64-linux-android` (64-bit only; see [Android](android.md#build-and-launch)). `ANDROID_NDK_HOME` overrides SDK discovery and must point to that exact NDK; installing it with SDK Manager does not replace an inherited runner path. `xtask` downloads a pinned Gradle 9.9.4 into `$XDG_CACHE_HOME/psess-packaging`; there is no Gradle wrapper in the repository.

Fetch Rust dependencies with `cargo fetch --locked`. Desktop builds require their target host; `xtask` chooses the GUI target itself and rejects `CARGO_BUILD_TARGET`.

Default CI runs Rust workspace tests (including GUI crates) and isolated native Tailscale control/DERP regressions on one Ubuntu x64 runner; it does not build release artifacts or repeat tests across platforms. Packaging and deployment workflows run only on explicit manual dispatch.

### Web client (wasm32-wasip1)

On a Unix build host, install the `wasm32-wasip1` standard library (`rustup target add wasm32-wasip1 --toolchain 1.100.1`) and Zig 0.15.2 for Ghostty and the C grammars. `cargo xtask build-web` sets `CC_wasm32_wasip1` and `AR_wasm32_wasip1` to Zig wrappers in `.dev/build/web-tools/bin/`; use the same wrappers for direct Cargo builds of the WASI target.

`cargo xtask build-web` always uses the release profile: debug wasm functions exceed browser engines' local-variable limits (V8 rejects the tree-sitter lexers). The bundle in `.dev/build/web` holds `index.html`, `boot.js` (the page's WASI shim and browser bridge), `app.wasm`, Makepad resources and notices. Compressible files of 16 KiB or more, except license and notice texts, are stored only as `<file>.gz`; the daemon serves them to browsers that accept gzip and decodes them for clients that do not.

To try the bundle, run `PSESS_WEB_ENABLED=true PSESS_WEB_DIR="$PWD/.dev/build/web" cargo xtask dev daemon` and open the daemon's address. Panics appear in the browser console. Staging a local desktop or `standalone-local` runtime copies the bundle if present. Native releases and containers never pick it up.

## Development commands

Run commands from the repository root:

```sh
cargo xtask build-daemon                # Cargo binary plus native runtime assets
cargo xtask dev daemon                  # run the isolated Rust daemon
cargo xtask dev daemon --watch          # rebuild/restart that dev process on source changes
cargo xtask dev app                     # build/run the native desktop client
cargo xtask dev app android --device <device-id>
cargo xtask dev app ios --device <device-id-or-simulator-udid>
cargo xtask dev cli ls                  # native CLI against the checkout dev home
cargo xtask build-web                   # browser client bundle in .dev/build/web
```

`cargo xtask dev daemon` starts the development daemon. There is no website build, Metro server, Expo prebuild, Electron renderer or Chromium debugging port.

For direct Rust iteration, `cargo build --locked -p psess-daemon --bin psess` compiles the executable. Use `cargo xtask build-daemon` when the run also needs staged skills, native runtime assets or packaging provenance. Cargo-only compilation is not a complete distributable runtime.

`cargo run -p psess-gui --bin psess-sessions` runs the client from the source tree: Makepad then loads fonts and icons from each crate's `resources/` directory through absolute build paths. `cargo xtask dev app` instead runs the staged bundle exactly as it is packaged (resources under `makepad/`, bundled daemon runtime), so packaging mistakes show up in development.

`psess-gui` enables `highlight-full` by default. To compile just the Rust and Markdown grammars for a local GUI build, run:

```sh
cargo build -p psess-gui --no-default-features --features highlight-rust,highlight-markdown
```

Other packs are `highlight-javascript`, `highlight-web`, `highlight-native`, `highlight-data`, `highlight-apps`, `highlight-scripts` and `highlight-go`. Cargo combines features across dependencies, so select just the GUI package for a reduced build.

`cargo xtask build-daemon` and `cargo xtask dev app` default to `dev-fast`: optimization level 1, incremental compilation, 256 codegen units and no LTO. Use `build-daemon --profile debug` or `dev app --profile debug` for unoptimized debugging. `build-gui` still defaults to `release`; `--profile dev-fast` selects the iterative profile explicitly. Dev and test builds retain line information for workspace code but omit dependency debug information, except for Ghostty to preserve Zig safety checks. Release keeps thin LTO with one codegen unit per crate, except four for the daemon and GUI crates. None of these profiles grants publication identity: `PSESS_NATIVE_RELEASE=1` remains a separate validated choice; see [release](release.md).

`psess daemon status` reports daemon liveness without running external provider/model discovery.
Its `providers` list is a cached observation (`providersCached: true`); `available` is `null`
until availability is known, with catalog `status` and `fetchedAt` retaining context.
The CLI's 1500ms status RPC deadline is unchanged. Use the existing
`list_available_providers_request`, `provider_diagnostic_request` or catalog refresh for
fresh provider diagnostics instead of treating basic status as a fresh provider probe.

## Build cache and retention

Commands launched by `xtask` share Cargo outputs across worktrees of the same Git common directory. They use `$XDG_CACHE_HOME/psess-build/v1/<repository-hash>/generation-<epoch>/target` (or `~/.cache` without `XDG_CACHE_HOME`), rotating generations every 30 days. A source archive without Git uses its canonical source directory as its cache identity. Cargo still fingerprints compiler, target, profile, features and source paths; switching worktrees does not promise reuse of workspace crates whose absolute resource paths changed.

An explicit `CARGO_TARGET_DIR` wins and is never adopted or pruned by housekeeping. It must be outside the internal managed cache tree; leave it unset to use that tree. The initial `cargo xtask` bootstrap and direct `cargo build` retain Cargo's own target-directory configuration; the shared directory applies to the product builds launched inside `xtask`. CI sets an explicit checkout target to retain its existing Rust-cache integration.

Mutable output stays source-bound: `.dev/build/native/<profile>` contains the staged daemon executable, skills and provenance; `.dev/build/gui` contains GUI bundles and mobile/Gradle staging. Compilation and copying out of a shared target hold a cache lease. Running a staged GUI releases that cache lease but pins its checkout bundle, so another worktree can build without replacing the running client's resources. Development launchers also pin native staging. Do not point a direct Cargo invocation at the managed internal directory; use `CARGO_TARGET_DIR` for operator-owned caches.

Optional accelerators require existing tools and never install them:

- `PSESS_SCCACHE=1` selects `sccache` from `PATH` unless `RUSTC_WRAPPER` is already set. It sets child `CARGO_INCREMENTAL=0` unless explicitly supplied: sccache does not cache incremental Rust compilations. Choose this mode for compiler-cache reuse rather than local incremental rebuilds; its external cache is not managed here.
- `PSESS_FAST_LINKER=1` selects `clang` with `mold`, or `ld.lld` when mold is absent, for native Linux GNU targets only. Explicit linker/target environment variables, `RUSTFLAGS`, or `CARGO_ENCODED_RUSTFLAGS` take precedence. The target-scoped flags do not replace Android NDK or Apple linkers. Missing requested tools fail with a prerequisite error.

`cargo xtask housekeeping` previews removal of old, marked cache generations, oldest first, toward a **20 GiB soft budget**. `--max-bytes N` changes that budget; `--apply` performs the listed removals. Current generations, active leases, and anything used within seven days are retained even above budget. No automatic deletion occurs during builds, and legacy checkout targets, explicit targets, downloads, artifacts, and external compiler caches are outside this command's ownership.

Add `--staging` to include this checkout's marked `.dev/build` tree only when unused for seven days and no build/development lease is held. It never removes `.dev/psess-home`, `.dev/gui-state`, or `artifacts/`. Review the dry run first; recreating deleted generations requires compilation. CI upload retention is documented in [release](release.md).

## Isolated state and endpoints

The ordinary native runtime defaults to `~/.psess` and port `6767`. Development launchers use `<checkout>/.dev/psess-home` and `127.0.0.1:6768`; they must not disturb an installed daemon or application.

The daemon development wrapper honors:

- `PSESS_HOME`: explicit isolated home.
- `PSESS_DEV_ROOT`: root for its default `.dev/psess-home`.
- `PSESS_LISTEN`: listening endpoint.
- `PSESS_SERVICE_DAEMON_PORT`: service port, defaulting the listen address to `0.0.0.0:<port>` when supplied.
- `PSESS_DEV_SEED_HOME`: copy durable agent/project JSON and configuration into an empty development home, not process IDs, sockets, or logs.
- `PSESS_DEV_RESET_HOME=1`: destructive reset of that development destination before seeding; use only with an explicitly disposable target.

The desktop `--run` launcher fixes its development home to this checkout's `.dev/psess-home`, defaults its listen endpoint to `127.0.0.1:6768`, and points the client's own state at `.dev/gui-state` (`PSESS_GUI_STATE_DIR`), so a development client never reads or rewrites the installed app's hosts, drafts or layout. Do not assume a custom daemon `PSESS_HOME` automatically changes the app launcher's managed home. To use another host instance, add it as an explicit client connection.

`PSESS_NODE_ENV=development` is a retained configuration name used for development-only provider behavior; it does not switch the daemon implementation to Node.

A mobile emulator's `localhost` is not the development machine. On an Android AVD use `10.0.2.2:6768` and a reachable daemon listen address, or an explicitly configured ADB reverse tunnel. Physical devices need a reachable LAN or VPN endpoint and the matching password. See [Android](android.md).

## Native builds

```sh
cargo xtask build-gui linux
cargo xtask build-gui macos
cargo xtask build-gui windows
cargo xtask build-gui android             # arm64 APK
cargo xtask build-gui android --arch universal --format aab
cargo xtask build-gui ios
cargo xtask package-desktop
```

Only run the desktop target matching the host OS. iOS requires macOS. `cargo xtask build-gui ios` without `PSESS_IOS_PROVISIONING_PROFILE`/`PSESS_IOS_SIGNING_IDENTITY` emits an explicitly unsigned device app archive, not an installable IPA. Android output without a release key is marked debug-signed. Build descriptors and client artifacts live under `artifacts/native/`; staged bundles, Android work directories and Gradle state live under `.dev/build/gui/`. See [release](release.md) before producing distribution artifacts.

Every build passes the client's identity at compile time (`PSESS_VERSION`, `PSESS_RELEASE_CHANNEL`, `PSESS_UPDATE_REPOSITORY`, `PSESS_BUILD_NUMBER`, `PSESS_BUILD_SOURCE_SHA`). Staged desktop builds (`build-gui`, `dev app`) also set `MAKEPAD_PACKAGE_DIR=makepad`: Makepad then opens resources at `makepad/<crate>/resources/…` relative to the working directory on Linux and Windows (the client switches to its executable directory at startup) and relative to `Contents/Resources` on macOS (`MAKEPAD=apple_bundle`). Android and iOS always use `makepad/` inside the APK assets or app bundle.

On Windows, the GUI uses the Windows subsystem and launches the bundled `daemon ensure` command with `CREATE_NO_WINDOW`; redirected standard streams alone do not prevent a console window. Managed executable probes and background restart launchers use the same flag, while foreground CLI launches keep their console. The daemon runs independently after the desktop exits.

On Windows, run `cargo test --locked -p psess-gui-platform --lib desktop_daemon_cli_starts_without_console_and_captures_output` to check that the daemon CLI has no console window, sees EOF on stdin, and can write captured stdout and stderr. Native Release does not run product tests.

Passession maintains Makepad directly in `packages/makepad/`, including the Android Java bridge. Implement shared input, drag selection, scrolling, text layout and rendering here; keep app-specific behavior in `packages/gui` and `packages/gui-platform`. All Makepad dependencies are local paths. The framework crates are not workspace members: Cargo selects platform-specific crates through the client dependency graph, with one root `Cargo.lock`. Run focused tests from the root, for example `cargo test --locked -p makepad-widgets --lib text_input`.

Do not track upstream releases or regenerate the tree. Backport individual fixes as needed, recording their origin in the commit. Review external dependencies such as `resvg`, Windows bindings and JNI separately. Preserve per-crate licenses, `UPSTREAM.json` (original archive checksums and revisions), the Android import records and the historical `VENDORED.md` notes. Git records subsequent changes.

The source watcher is disabled when `MAKEPAD_PACKAGE_DIR` is set: staged builds have no live reload; plain `cargo run` keeps it.

`zbus-secret-service-keyring-store` uses a root `[patch.crates-io]` override so the Linux Secret Service store uses the shared Tokio-only zbus without its async-io executor; see its `VENDORED.md`.

Additional narrow patches share existing dependencies: `packages/terminal/vendor/portable-pty` uses the workspace's nix/winreg versions and `packages/daemon/vendor/node-semver` omits miette diagnostics without replacing its Node-compatible range parser. Each retains its license, upstream manifest and `VENDORED.md` provenance; remove a patch when upstream supports the same dependency graph.

Packages copy the `resources/` directory of every Makepad-aware crate in the `psess-gui` dependency closure, minus the reviewed `excluded` files in `packaging/resource-notices.json`. A font without a digest-bound, revision-pinned license entry fails the build; so does a Cargo dependency without license text (add a revision-pinned entry to `packaging/cargo-notice-supplements.json`, never an SPDX template) and a natively built library whose pinned source changed without a reviewed `packaging/native-notices.json` entry (see [release](release.md#distribution-requirements)).

Embedded Tailscale builds use `<target>/psess-tailnet/` for verified module downloads, Go cache and target-specific libraries. `xtask` packages a DLL or shared object beside the Windows or Linux desktop executable and an Android shared object in each ABI's JNI directory. The macOS and iOS GUI builders set `PSESS_TAILSCALE_STATIC_DIR` to link the selected archive into the app; this is not a runtime search path. The SDK and standalone daemon consume the proxy handle without building or linking an embedded node. Go dependency licenses and the Go runtime license join the app's notices. Use `build-gui` for a complete bundle.

Run native engine regressions from `packages/tailnet/native` with `GOTOOLCHAIN=local GOMAXPROCS=2 go test -mod=readonly -p=2 . ./tsnet`. They use isolated local control/DERP servers, not a real account. Linux runtime key storage requires an unlocked Secret Service and a session bus; missing secure storage is an explicit feature error, never a plaintext fallback.

### Fonts

The theme's five text families (`THEME_FONT_REGULAR`, `_BOLD`, `_ITALIC`, `_BOLD_ITALIC`, `_CODE` in `packages/gui/src/theme_makepad.rs`) retain their bundled fonts. Startup and appearance/preference changes resolve the UI/mono preferences on a worker through `psess_gui_platform::appearance::system_fonts`:

- Proportional roles prefer the OS UI face and an eager Hangul face, then the bundled chain. The eager lookup is a startup optimization, not a list of supported scripts.
- Code keeps the requested mono face or Jetendard first, preserving existing Latin and Hangul metrics; bundled emoji remains available.
- When either UI or background layout encounters an uncovered glyph, a shared queue requests an installed font for that Unicode character and style. Discovery runs off the UI thread and appends validated faces without replacing glyphs already covered by the family. No script whitelist or new bundled language pack is required.
- Native discovery preserves collection indices and variable-font axes. The renderer requires an eligible sfnt outline face; system font availability is not a promise of complete bidirectional paragraph layout.

A locale or font preference change takes precedence over refocusing the window. Repeated focus changes share a single resolution, with at least 30 seconds between same-request probes. Android keeps the selected fonts across activity resumes. A new desktop probe can pick up installed or changed fonts, including a different file under the same family name, and retry prior fallback misses. Pending discovery and per-family Unicode deduplication are bounded; overflow retries without permanently excluding characters, and unavailable characters eventually stop requesting work.

Completed discovery invalidates synchronous and asynchronous layouts, typography-dependent caches and wrapped diff row heights. System faces get ascender/descender adjustments to fit the primary face's line height. The first frame draws immediately with the bundled fonts; when discovery completes, text is laid out again with the system fonts. `system fonts: …` and `system font fallback: …` log the chosen sources. Accessibility text scale still owns size changes.

## Source ownership

- Rust daemon: `packages/daemon/src`; CLI commands in `cli/`, providers in `providers/`, installation and process ownership in `daemon_control/`.
- Native client: `packages/gui` (Makepad shell, theme, common widgets, `src/features/*`), `packages/gui-core` (host connections, directory synchronization, persisted client state), `packages/gui-platform` (desktop activation, updater, notifications, pickers, audio, Android/iOS sources).
- Embedded Tailscale: `packages/tailnet` (Rust lifecycle, portable Go/C engine, maintained tsnet source and encrypted state), OS credential providers in `packages/gui-platform`, transport and host policy in `packages/client` and `packages/gui-core`.
- Terminal emulation: `packages/terminal` (`psess-terminal`, Ghostty VT for daemon screens, terminal tabs and logs) and its vendored `libghostty-vt-sys` build-script patch under `vendor/`.
- Native build, packaging and release: `xtask/src`; packaging resources and the Android Gradle project: `packaging/`.
- Rust SDKs: `packages/client`, `packages/protocol`, `packages/plugin`, `packages/highlight`.

Use Rust instrumentation for daemon and client work. Browser/CDP and React profilers do not profile the native client. A development mock provider can test controlled UI states but is not evidence of real provider interoperability.

Platform completions share Makepad's action batch with unsolicited events.
This delivery is not a redraw signal: only the instance with a pending request
for the completion's token may consume the reply and invalidate its UI. Match and
remove that token before converting the payload, scheduling work, or redrawing.

## Scripts, logs, and diagnostics

Workspace setup and services remain daemon-side shell/PTY operations. The client exposes start/stop and **read-only logs**; interactive shells are separate Terminal tabs ([terminal activity](terminal-activity.md)).

Inspect the selected home's `daemon.log` and native CLI status. Keep diagnostic captures free of credentials and unrelated user state. A script or provider process is owned by the host daemon, never the mobile client.

**Settings → Appearance → Graphics** limits repainting to 30 Hz by default
or 10 Hz on Low-end. High performance leaves pacing to the display. All
three modes paint on demand without limiting message delivery or input.

Local builds do not watch source files by default. Set `PSESS_LIVE_RELOAD=1`
when running the desktop client from source to reload Makepad live edits.
Packaged clients do not watch source files.

Set `PSESS_FRAME_TRACE=1` in the native client's environment to write a one-second
frame summary to stderr, including when the window is idle. `event_ms` excludes
Makepad `Draw` dispatch (`draw_ms`); on X11, `render_ms` separately measures native
rendering and presentation. Timer totals use the caller that started each timer.
Layer entries are keyed by the `Layer::begin` call site and report repaint/replay
counts. Redraw and next-frame entries report requests, which may coalesce into
fewer actual draws or events. This is wall-clock timing, not a CPU profile.
`max_draw_ms` and `max_render_ms` show the slowest draw and render in that
interval. `draw_calls`, `instances`, and `new_glyphs` count submitted batches,
instances and newly rasterized glyphs. `text_cache_peak_bytes` estimates the
UI layout and shaping cache footprint; `texture_cpu_peak_bytes` samples CPU
pixel buffers at the end of draw. Neither measures process memory or GPU
allocations. `split_repairs` counts frames with two repair rectangles and
`repair_pixels_saved` counts pixels excluded from their bounding box. With
the pixel oracle on, submission totals include the reference render too.
`instance_upload_bytes` measures transfers; `instance_cpu_peak_bytes` and
`instance_gpu_peak_bytes` sample reserved instance capacity, not driver memory.
`idle_pool_peak_bytes` includes inactive draw items. `damage_projected` and
`damage_staged_bytes` distinguish bounds work from staged input copies;
`checked_lists` and `reused_lists` report validation and subtree reuse.
`skipped_passes` counts unchanged window and texture passes that needed no
GPU submission. The EGL pixel oracle deliberately renders those window
frames to compare the previous pixels against a fresh full render.
`synthetic_hover` counts stationary pointer refreshes. `editor_shaped_rows`
and `editor_reused_rows` cover editing. `layout_quanta`, `layout_cancelled`,
`layout_wait_us` and `layout_cancelled_us` report asynchronous layout slices,
cancellations, cumulative queue delay and discarded processing time.
`surface_sync_waits` and `surface_sync_wait_ms` cover synchronous Metal waits.
`core_queue_peak` and `core_queue_oldest_ms` are the highest pending event count
and oldest-event age sampled before a core drain during the interval.
Without the opt-in, no reporter starts and the hooks do not sample clocks or
collect data.

Check the `GPU renderer:` startup line or **Settings → Diagnostics → Run
diagnostic** (`client.gpu`) for the actual renderer and its software-rendering
flag. On X11, compare `next_frame` and `render_passes` during active animation
against the lower of the graphics limit and the display's refresh rate.
A software EGL session can report a paced
fallback instead of blocking in the swap; a lower `render_ms` in that case moves
the wait into the event loop and does not by itself measure GPU work.

On GL, D3D11, and Metal, `texture_uploads` and `texture_upload_bytes` count
CPU-backed texture transfers and submitted texel bytes (not row padding,
driver staging, mip generation, or render-target allocation). A new glyph
atlas page is still initialized in full. Later glyphs can update separate
rectangles so that distant changes need not upload the pixels between them.

Use the Linux X11 glyph probe to compare newly rendered grayscale and color
glyphs against full atlas updates and report bytes per glyph. It uses a private
D-Bus session and no daemon. Run it from the repository root:

```sh
cargo build -p psess-gui-platform --example glyph_upload_probe
xvfb-run -a python3 tools/glyph-upload-probe.py target/debug/examples/glyph_upload_probe
```

Pass `--mesa-gles 2.0` to exercise the scratch-row path, and `--emoji-font PATH`
if Noto Color Emoji is not installed at the default path. Omit `xvfb-run` to
check the active X11 display. The probe opens three short-lived windows
in sequence: full uploads, direct sparse uploads and deferred rasterization.

### Window damage verification

Set `PSESS_FULL_REDRAW=1` before launching the app to bypass retained window
damage on EGL and Windows or force full repair on macOS and iOS. On X11
`render_frames` counts repaint iterations with work; a frame can include
several `render_passes` during a transition.
`render_ms / render_frames` includes time spent in presentation and should
not be interpreted as GPU execution time.

Android uses EGL partial presentation when the buffer age and damage history
permit it. No system property is needed. To compare logical damage with a
full render, set `adb shell setprop debug.psess.verify_damage 1`, restart the
app and read `psess_damage` in logcat. The oracle bypasses EGL damage hints;
set the property to `0` and restart to test actual presentation again.

On Linux, build a debug client and daemon. The pixel oracle requires Python
with Pillow, X11, and a private `dbus-run-session`:

```sh
cargo build --locked -p psess-gui --bin psess-sessions -p psess-daemon --bin psess
xvfb-run -a -s '-screen 0 1280x1000x24 -nolisten tcp' \
  dbus-run-session -- env PSESS_ORACLE_PRIVATE_BUS=1 \
  python3 scripts/damage-oracle.py --app target/debug/psess-sessions \
    --cli target/debug/psess --log target/damage-oracle.log
```

The harness uses an ephemeral loopback daemon and temporary HOME, PSESS,
and XDG state. Omit `xvfb-run` to exercise the actual X11 driver; the test
briefly focuses and operates only its own window. `--screenshots DIR` saves
the scripted UI stages. Use `--compact` for a 420×760 logical-pixel window
with a live mock stream, touch flings, navigation, and sheets; set `--dpr`
to match the X11 display's `Xft.dpi / 96` when testing display scaling.
The app's `PSESS_VERIFY_DAMAGE=1` oracle copies the previous full frame from
an FBO and applies this frame's logical damage. It compares that candidate
with a full render of the same scene, independent of EGL buffer age. It
always presents the full reference and continues after a mismatch. The
log distinguishes EGL repair fallbacks from full logical damage; the
harness fails if no partial frames were compared. On mismatch, it retains
diagnostics and the first few candidate/reference PNG pairs.
Use `--profile` and then `--profile --full` for uncaptured spinner and sheet
wall-clock timings. Do not use oracle readbacks to measure cost.

#### macOS IOSurface verification

IOSurface is the default macOS presenter. Quit the development client between
runs. `dev app` isolates client state; use a development daemon (`cargo xtask
dev daemon` on port 6768) and a disposable test session.

```sh
# Same-frame pixel check (not a performance run)
env -u PSESS_FULL_REDRAW PSESS_DAMAGE_ORACLE=1 PSESS_FRAME_TRACE=1 \
  cargo xtask dev app 2>&1 | tee /tmp/psess-metal-oracle.log
# Time the default and forced-full repair modes without oracle readback.
env -u PSESS_FULL_REDRAW -u PSESS_DAMAGE_ORACLE PSESS_FRAME_TRACE=1 \
  cargo xtask dev app 2>&1 | tee /tmp/psess-metal-partial.log
env -u PSESS_DAMAGE_ORACLE PSESS_FULL_REDRAW=1 PSESS_FRAME_TRACE=1 \
  cargo xtask dev app 2>&1 | tee /tmp/psess-metal-full.log
```

In the oracle run, exercise an idle window and a running spinner; type, scroll,
open and close a sheet, and trigger compact navigation at narrow width. Drag
the window edges and corners slowly and quickly, including across the compact
breakpoint. Look for stretched or stale frames, jumps, or black flashes while
the pointer is still down. Enter and exit native fullscreen and move the window
between different DPI/profile displays; verify it stays sharp, oriented, and
the same color. Also check occlusion/minimize/restore and sleep/wake. Repeat at
120 Hz if available and check a Studio screenshot.

Report the Mac/GPU, macOS, display size/scale/refresh and profile, `result=equal`
counts by age (including age >1), `result=mismatch` counts and the first
mismatch line, and any `psess_metal_surface retry` or `full repair` diagnostics.
A run with only `result=full` does not exercise partial repair. Live resize
renders and publishes full frames synchronously; verify the oracle returns to
`result=equal` on later partial frames after resize, fullscreen, and display
changes. A mismatch is never presented; the window rerenders in full on the
same presenter and disables partial repair for the rest of that window's life.

For the timed runs, report per scenario `surface_presents`,
`surface_repair_pct` (mean repaired pixel area), `surface_reuse_waits`,
`surface_deferred`, `surface_publish_ms / surface_presents` (encoding through
Core Animation commit), and `texture_upload_bytes`. The submission rate is
`surface_presents / interval`, including live resize; neither that rate nor
`render_frames` measures scanout. Compare steady-state and live-resize rates
between the two timed modes and against the prior build if available. Live
resize waits on the UI thread for GPU completion and needs a fresh surface
at each new size; at high resolutions this can lower throughput. Use Instruments
or a high-speed camera for true GPU time and display latency. The steady-state
path has no intentional extra display tick after completion.

#### iOS IOSurface verification

IOSurface is the iOS presenter (minimum iOS 15). Build and install a development
app as described under [development commands](#development-commands). Then quit
and relaunch it with `PSESS_DAMAGE_ORACLE=1` and `PSESS_FRAME_TRACE=1`; leave
`PSESS_FULL_REDRAW` unset. In an Xcode Run scheme, set these under **Arguments →
Environment Variables**. For an already-installed build:

```sh
# Booted simulator; SIMCTL_CHILD_ passes environment values to the app.
SIMCTL_CHILD_PSESS_DAMAGE_ORACLE=1 SIMCTL_CHILD_PSESS_FRAME_TRACE=1 \
  xcrun simctl launch --terminate-running-process --console-pty \
  booted sh.paseo.sessions

# Physical device, using its devicectl identifier.
xcrun devicectl device process launch --device <device-id> --terminate-existing --console \
  --environment-variables '{"PSESS_DAMAGE_ORACLE":"1","PSESS_FRAME_TRACE":"1"}' \
  sh.paseo.sessions
```

1. Watch an idle window and a running spinner. Type and delete with the keyboard
   open and closed; fling-scroll a long list, open and dismiss sheets, and
   navigate in compact width. Check safe areas, touch/long-press, and IME input.
2. Rotate with the keyboard hidden and shown. On iPad, resize in Split View or
   Stage Manager and cross the compact breakpoint. Expect a sharp full repaint
   at changed sizes, no stretching or inversion, and partial matches afterward.
3. Background during a fling or spinner; return to the app and confirm a full
   first repaint. Trigger a memory warning (Simulator: **Debug → Simulate Memory
   Warning**) and verify surfaces are rebuilt with a full repair. Use Instruments
   to check for no renderer GPU submissions in the background or during idle.
4. Use physical hardware to verify orientation, transparency, and color parity
   against a prior build, especially on a P3 screen. The oracle compares Metal
   pixels, not Core Animation's composited output. Repeat with ProMotion at up
   to 120 Hz (actual rate is chosen by iOS).

Report device/OS, scale and refresh rate, `result=equal` counts by age, mismatch
and retry diagnostics, deferred frames, and results after each lifecycle change.
For performance, relaunch twice with the oracle unset and trace enabled: first
with default retained repair, then with `PSESS_FULL_REDRAW=1`. Compare
`surface_presents / interval`, `surface_repair_pct`, `surface_reuse_waits`,
`surface_publish_ms / surface_presents`, upload bytes, and GPU time/energy in
Instruments. `surface_presents` counts submissions, not scanout. The display link
should pause once no animation, repaint, or surface reuse wait remains.

### UI motion

First-party motion lives in `common::transition`. Choose an `Intent` for a bounded
change (navigation, peer switch, cover, hover/press, disclosure, feedback, or settling
position). `Intent::resolve` selects Material on Android, Cupertino on iOS, and the
desktop style on macOS, Windows and Linux. Add a style by mapping the semantic intent
to a shared timing spec and, where needed, a pure `Pattern`; use `resolve_for` to
exercise every style family in tests. This is app-owned motion, not a native OS
animation API; `Spec::IMMEDIATE` is available for intentional snap paths.

Drive the intent through `Transition`; app dispatch coalesces its `NextFrame` requests
onto one stream. On each wake update only the retained surface's transform/opacity or
shader instance. Keep geometry at its settled position, and never run widget layout
or text measurement, invalidate a child draw tree, or allocate on each tick. Prefer
draw-list transforms; for subtree fades that must use an offscreen texture, capture
once at the motion boundary, composite the cached image, and release it at settle.
Keep input ownership independent of render retention and leave modal Back routing first.

For repeating indicators use `Loop` timing/easing with the visibility-aware
`common::clock` scheduler below, not `NextFrame`. The frame trace reports aggregate
event, draw and render costs; compare a single motion window with an idle window and
check the retained layer counters for unexpected paints. Texture memory estimates use
physical pixel dimensions × bytes per pixel × number of simultaneous attachments.

### Indicator redraws

Draw time-dependent GUI indicators through `common::clock`. Register a
painted area at its next visible content boundary (`register_until`) or
use `register_every` for finite visual steps; never register while measuring.
The clock owns one timeout. Status rings tick at 8 Hz; transient loading
motion can tick at 30 Hz. Repeating motion is capped at 4 Hz when unfocused
and stops when the app is backgrounded or the indicator is detached, clipped
out, or fully covered. Record guaranteed opaque cover rectangles with
`occlude` in the surface's retained draw list;
translucent scrims and rounded corners are not covers.

Use the painter's retained spinner for rotating arcs: it changes only
the shader instance and does not invalidate the widget or its layout.
When an indicator must change text or geometry, retain it separately
from expensive layout (e.g. a timeline row's Markdown); expire copy
feedback once, not on every frame. Use `NextFrame` only for actual
interaction or bounded layout/motion such as an opening sheet.

## Checks

See [testing](testing.md) for Rust, GUI, SDK, and real-runtime checks. Run the appropriate checks only when authorized by the assignment. A CI job definition, compilation, or a unit test is not an actual platform smoke test.
