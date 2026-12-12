# Mac App Store (TestFlight) build of the macOS app — exploration

Status: exploration only; nothing in code or workflows was changed (task #2533).

## Recommendation

**Go, but as a distinct sandboxed variant, and only after one decision.** The
blocker is not signing; it is that the macOS app today runs the Rust core as a
separate, unsandboxed child process that shells out to ffmpeg/ffprobe/qlmanage.
Neither works inside the App Sandbox. The iOS app already solves this by linking
the core in-process (`core/src/ios.rs`, `core/src/embed.rs`), so the shortest
path is to reuse that embedding on macOS. Estimate: roughly 3–4 weeks of focused
work (about 17–25 days, table below), dominated by the in-process core and the
ffmpeg replacement. The Developer ID .pkg stays as is.

Decision the owner must make first: is a Mac App Store variant allowed to lose
features that need ffmpeg (see "ffmpeg" below)? If not, the cost roughly doubles
(ffmpeg as sandbox-inherited helper binaries, with its own App Review risk).

## What today's build is

- Only Developer ID is built: `.github/workflows/release.yml:396-505` (`app-macos`)
  imports a Developer ID cert (`:421-471`) and calls `release-macos.sh` with
  `--sign … --notarize` (`:485-501`). It publishes a notarized `.pkg`.
- `release-macos.sh` assembles the `.app` itself from a SwiftPM binary
  (`:116-160`, bundle at `:174-200`), writes its own Info.plist (`:213-248`),
  copies `reelvault-core` into `Contents/Resources` (`:182-187`), and signs with
  `--options runtime` and **no `--entitlements`** (`:269-283`).
  There is no `.entitlements` file anywhere under `macos/`
  (only `macos/ReelVault/Info.plist` exists).
- The app is a SwiftPM executable target (`macos/Package.swift:16-37`),
  deployment target macOS 15 (`macos/Package.swift:11`). `release-macos.sh:243`
  says `LSMinimumSystemVersion` 13.0 — inconsistent with Package.swift; fix when
  producing the store Info.plist.

## What the App Sandbox forbids or needs entitlements for

| # | Behaviour | Where | Sandbox consequence |
|---|-----------|-------|---------------------|
| 1 | App spawns `reelvault-core` as a child `Process` | `macos/ReelVault/Utilities/ServerLauncher.swift:127-150` (spawn), `:72-123` (lookup) | A sandboxed app may only exec helpers that are signed with the sandbox + `com.apple.security.inherit` entitlement and live inside the bundle. Today's daemon is signed with hardened runtime only (`release-macos.sh:274-278`), so it would be killed. Either sign it as an inheriting helper, or (preferred) stop spawning it. The lookup also probes `/usr/local/bin`, `/opt/homebrew/bin`, `~/.cargo/bin` and walks up from cwd (`ServerLauncher.swift:92-107`); those must go in the store build. |
| 2 | Daemon listens on loopback TCP and the app connects to it | `core/src/main.rs:57` (`--host 127.0.0.1`), `:370-386`; `ServerLauncher.swift:151-170` | Needs `network.server` (daemon) and `network.client` (app). Disappears if the core is in-process. |
| 3 | `--remote`: LAN TLS listener + mDNS advertisement | `core/src/main.rs:80-110`, `:456-470`, `core/src/discovery.rs:15-41` | Needs `network.server`; mDNS/Bonjour needs `NSBonjourServices` and `NSLocalNetworkUsageDescription` in the plist (iOS has them: `ios/ReelVaultiOS/Info.plist:32-37`; macOS plist has none, `macos/ReelVault/Info.plist`). Can be left off in the store build. |
| 4 | LAN daemon discovery (Bonjour browse + subnet port scan) | `kit/Sources/ReelVaultKit/Networking/ServerDiscovery.swift:46-60,98-100` | `network.client` plus the Bonjour plist keys. Subnet scan is plain outbound TCP, fine. |
| 5 | Loopback media proxy listener in the app | `kit/Sources/ReelVaultKit/Media/LoopbackMediaProxy.swift:37,62-64` | `network.server` (NWListener). |
| 6 | Library folders are typed as paths or picked, then read by the daemon | `macos/ReelVault/Views/AddLibraryDialog.swift:267-275` (NSOpenPanel), `macos/ReelVault/Utilities/PathCompletion.swift:97-100` (home dir listing) | Needs `files.user-selected.read-write`. A path typed in the text field is **not** granted; only panel-picked URLs are. Folders must be persisted as security-scoped bookmarks and re-opened (`startAccessingSecurityScopedResource`) on every launch — nothing in `macos/` or `kit/` does this today (no match for `bookmark`). Library locations are stored as plain paths in the DB (`library_locations`, `CLAUDE.md` schema). `PathCompletion` would only see the container. |
| 7 | File watching of library folders | `core/src/main.rs:295` (watcher monitors added locations) | Works on bookmark-granted folders only while access is open; removable/NAS volumes need the user to grant them. |
| 8 | In-place rewrite of original video files (location atom, creation_time) via ffmpeg + `rename` | `core/src/metadata.rs:740-770`, `:854`; UI text `macos/ReelVault/Views/LocationPickerView.swift:205`, `macos/ReelVault/Views/CaptureDateView.swift:105` | Needs read-write on the folder (not only the file): the temp file is created beside the original and renamed over it. Granted by a read-write folder bookmark, but see row 9. |
| 9 | ffmpeg / ffprobe subprocesses (metadata, thumbnails, loudness, proxies, transcodes) | resolver `core/src/ffmpeg.rs:36-70` (env var, next to the daemon, PATH); thumbnails `core/src/thumbnails.rs:754`; proxies `core/src/proxies.rs`; bundled by `release-core.sh:134-145` into the core package, **not** into the `.app` (`release-macos.sh:182-187` copies only the daemon) | Sandbox forbids exec of anything outside the bundle that isn't an inheriting helper, and PATH/Homebrew ffmpeg is unreachable. Static third-party ffmpeg (evermeet.cx, `release-core.sh:139-140`) is GPL/LGPL-mixed and would need sandbox-signing and a licence review. This is the largest item. |
| 10 | `qlmanage` for QuickLook posters | `core/src/thumbnails.rs:1092-1127` | `/usr/bin/qlmanage` exec is blocked by the sandbox. Replace with `QLThumbnailGenerator` / AVFoundation in-process (Swift side or the helper below). |
| 11 | `rv-frameshot` AVFoundation helper, compiled by `swiftc` at core build time, embedded as bytes and extracted to `std::env::temp_dir()` then exec'd | `core/build.rs:13-18`, `core/src/thumbnails.rs:1018-1050` (extract + chmod 755), `:1075` (exec) | Exec of a file written at runtime is not allowed (it is unsigned, outside the bundle). Ship it as a signed inheriting helper in `Contents/MacOS` or call AVFoundation in-process (the iOS build already cannot exec it). Also `temp_dir()` is the container tmp under the sandbox; fine for data, not for exec. |
| 12 | `exiftool` shell-out for XMP | `core/src/xmp.rs:714,750` | Not bundled; absent from a sandboxed environment. Feature degrades or is dropped. |
| 13 | `sh -c` / `kill` shell use | `core/src/ffmpeg.rs:212-241`, `core/src/proxies.rs:1684` | Test code only (`#[cfg(test)]` modules); no action. |
| 14 | Core data/cache locations use the real home directory | `core/src/config.rs:266-271` (`~/Library/Caches/ReelVault`), `core/src/bin/cli.rs:721-738` (`~/Library/Application Support`); app side `macos/ReelVault/Utilities/RecentCatalogs.swift`, `kit/.../Sync/SyncManager.swift:608` | Under the sandbox `dirs::home_dir()` resolves into the container, so catalogs/caches silently move to `~/Library/Containers/<id>/Data/…`. Existing Developer ID users' catalogs would not be seen. Pass explicit dirs (iOS already does: `core/src/embed.rs:164,217`). Opening an existing `.db` from `OpenCatalogDialog` (`macos/ReelVault/Views/OpenCatalogDialog.swift:159-170`) works via the panel but needs a bookmark to survive restarts, and SQLite needs the `-wal`/`-shm` siblings, which a single-file grant does not cover (open via folder grant or copy into the container). |
| 15 | Open with default player / reveal in Finder | `macos/ReelVault/Views/GridView.swift:310,316`, `macos/ReelVault/Views/ListView.swift:395,401`, `macos/ReelVault/Views/DetailView.swift:550`, `kit/.../ViewModels/GridViewModel.swift:3043` | `NSWorkspace.open` on a file works if the sandbox has access to it (bookmark). External URLs are fine. |
| 16 | Drag-and-drop hand-off of files to editors | `macos/ReelVault/Utilities/DragExport.swift:12-14` (`NSItemProvider(object: URL as NSURL)`) | Dragging a file URL the app can read works; the receiving app gets a sandbox extension only for URLs the sandbox actually holds. Needs the bookmark access above. |
| 17 | Update check against api.github.com every 24 h, with an update banner | `macos/ReelVault/Utilities/UpdateChecker.swift:16`, call site `macos/ReelVault/Views/ContentView.swift:168-177` | Allowed technically (`network.client`), but App Store apps must not advertise or install outside updates (App Review 2.4.5 / 4.x style rejection). Compile it out in the store build, as `STANDALONE_MODE` already compiles out discovery (`macos/ReelVault/Views/ContentView.swift:1569,1592`). Also drop the auto-update item from the roadmap for the store variant (`CLAUDE.md`, release section). |
| 18 | Parent-watchdog `--exit-with-parent` | `core/src/main.rs:135,174` | Irrelevant if the core is in-process. |
| 19 | Launch agents / login items | none found (no `SMAppService`, `LaunchAgent` match in `macos/` or `kit/`) | Nothing to do. |
| 20 | AVPlayer playback of local originals and HLS from the local proxy | `macos/ReelVault/Views/AVPlayerNSView.swift` | Needs file access (row 6) and `network.client` to loopback. |

Minimum entitlement set for the store build: `com.apple.security.app-sandbox`,
`com.apple.security.network.client`, `com.apple.security.network.server`
(loopback proxy; LAN advertise only if kept),
`com.apple.security.files.user-selected.read-write`,
`com.apple.security.files.bookmarks.app-scope`. Add
`com.apple.security.cs.allow-jit`/`disable-library-validation` only if a helper
demands them (avoid). Also needed: `ITSAppUsesNonExemptEncryption` = false in the
plist (iOS has it, `ios/ReelVaultiOS/Info.plist:28-29`; the macOS plist does
not), an `LSApplicationCategoryType`, and an App Store–valid icon set
(the app ships a bare `.icns`, `release-macos.sh:189-198`).

### Why the in-process core is the right shape

`core/Cargo.toml:16` already builds `staticlib`; `core/src/lib.rs:41-47` gates
`embed.rs`/`ios.rs` to iOS/Android, and `core/src/embed.rs:197-239` starts the
gRPC server on `127.0.0.1:<ephemeral>` inside the host process with explicit
data/cache dirs. The iOS app consumes it as an xcframework
(`ios/build-core-xcframework.sh`, project memory: `make xcframework`). Extending
that to `target_os = "macos"` removes rows 1, 2, 11, 18 and most of 14 and fixes
the "unsigned helper" problem. It does **not** remove ffmpeg (row 9): the iOS
port dropped ffmpeg for AVFoundation, so features lean on the OS decoder there.
A macOS store build would take the same reduced path (AVFoundation metadata and
thumbnails/scrub frames; no ffmpeg-based proxies/transcodes, no in-place
metadata rewrite, no loudness graph — those rely on ffmpeg:
`core/src/metadata.rs:740`, `core/src/proxies.rs`, `DetailGraphsPanel.swift:47`).
Verify exactly which RPCs return "unsupported" in the iOS build before sizing
the feature loss.

## Secrets and Apple setup

Already in the repo (named in workflows):

- `APPLE_TEAM_ID`, `APPLE_API_KEY_P8_BASE64`, `APPLE_API_KEY_ID`,
  `APPLE_API_ISSUER_ID`, `KEYCHAIN_PASSWORD`
  (`.github/workflows/ios-testflight.yml:8-9`, used at `:127,144,178-179`;
  `release.yml:145-146,160-162`). The API key can upload to App Store Connect for
  macOS too (`altool --upload-app --type macos`).
- `IOS_DIST_CERT_P12_BASE64`, `IOS_DIST_CERT_PASSWORD`
  (`ios-testflight.yml:11-12,72-73`): an **Apple Distribution** cert. A
  distribution cert is valid for macOS as well, so it can likely be reused, but
  confirm the .p12 holds the "Apple Distribution" identity and not only
  "iPhone Distribution" legacy naming.
- `APPLE_CERTIFICATE_P12_BASE64` / `_PASSWORD`: Developer ID Application and
  Installer (`release.yml:97-139`, `:421-471`). Not valid for the store.

Missing (owner action in the Apple developer portal / App Store Connect):

1. **Mac Installer Distribution** ("3rd Party Mac Developer Installer") cert.
   The Mac App Store `.pkg` must be signed with it, and no existing secret holds
   one (the repo has Developer ID Installer only). New secret.
2. **Mac App Store provisioning profile** for the macOS bundle id
   (`com.reelvault.app`, `release-macos.sh:213`) — new secret, analogous to
   `IOS_PROVISION_PROFILE_BASE64` (`ios-testflight.yml:13`).
3. An **App Store Connect app record** for macOS. The bundle id `com.reelvault.app`
   is already used by the Developer ID build; the same id can be used in a Mac App
   Store record if it is registered as an explicit App ID. Sandbox-container
   migration is not an issue for a brand-new store identity.
4. Export compliance (`ITSAppUsesNonExemptEncryption`), privacy policy URL,
   screenshots and review notes. The app needs a daemon/library to demo; App
   Review needs a way to see content (a bundled sample library or a demo server).
5. Version rule: the store requires a monotonically increasing `CFBundleVersion`
   (`macos/ReelVault/Info.plist` hardcodes `1`; the release script uses the
   semver for both, `release-macos.sh:231-234`). Use the CI run number as build.

Reference implementation (not in this repo, cited from the task): Star's
`gui/appstore_release.sh` and the `macos-testflight` job of
`.github/workflows/cli.yml` in `brianm998/starry_timelapse_airplane_remover`.
This session could not read that repository; its shape (sandboxed entitlements,
embedded profile, `productbuild` with the Installer cert, `altool` upload) should
be copied for the packaging step.

## Work breakdown

| # | Task | Size |
|---|------|------|
| 1 | Decide feature scope of a sandboxed variant (ffmpeg-dependent features keep/drop); check App Review stance on an app whose main job is cataloguing arbitrary folders | S (0.5d) |
| 2 | Build the core as a macOS static lib / xcframework and start it in-process (extend `core/src/lib.rs:41-47` gating, `embed.rs`, `ios.rs` to macOS; arm64+x86_64 slices) | L (4–6d) |
| 3 | Replace subprocess uses for the store build: AVFoundation-only metadata/thumbnail path as on iOS; replace `qlmanage` and `rv-frameshot` exec (rows 9–11) | L (4–6d) |
| 4 | Security-scoped bookmarks for library folders and catalog files: persist, resolve on launch, hold access while the watcher runs; fix typed-path add flow and `PathCompletion` (rows 6, 7, 14) | M (3–4d) |
| 5 | Compile-time switch (e.g. `APPSTORE_MODE`, like `STANDALONE_MODE`) to remove update checker, daemon-binary search, LAN advertise, and unsupported menu items; Info.plist/entitlements/icon/category/encryption keys | M (2d) |
| 6 | Packaging script (`release-macos-appstore.sh`): assemble app, embed profile, sign with `--entitlements`, `productbuild` with Mac Installer cert | M (2d) |
| 7 | CI job `macos-testflight` modelled on `ios-testflight.yml` and Star's job; new secrets wired | M (1–2d) |
| 8 | Owner setup: Mac Installer cert, Mac App Store profile, App Store Connect macOS record, privacy/metadata | S (0.5–1d, owner) |
| 9 | Test under sandbox on a clean account: scan, thumbnails, playback, drag-out, reconnect after relaunch (no XCUITest on the owner's screen; manual or offscreen) | M (2–3d) |
| 10 | App Review submission iterations (post-TestFlight only; TestFlight external testing also needs beta review) | S–M |

Total ≈ 19–27 days. If ffmpeg must be kept (row 9), add ~5–8 days and a licence
review for a signed, inheriting ffmpeg helper.

## Risks

- Feature loss relative to the Developer ID build is real (in-place metadata
  rewrite, proxies, loudness). Present the two builds to users as distinct.
- A sandboxed bundle with the same bundle id as the notarized one
  (`com.reelvault.app`) cannot share state with it; migration of existing
  catalogs requires the user to re-grant folders.
- `.github/workflows/ci.yml` has no macOS sandbox test; a sandbox regression is
  invisible until the TestFlight build runs.

## Go/no-go

Go, staged: tasks 1 and 8 first (cheap, owner-side), then 2–3 behind the
feature-scope decision. If the owner is unwilling to accept the ffmpeg-free
feature set, the answer becomes no-go for now, because shipping ffmpeg as
sandboxed helpers is the high-risk, high-cost route.
