<div align="center">

<img src="assets/brand/app_icon.svg" width="88" height="88" alt="ClipboardX Logo" />

# ClipboardX

[English](README.md) · [简体中文](README.zh-CN.md)

<p align="center" style="display: flex; justify-content: center; align-items: center; gap: 6px; flex-wrap: wrap;">
  <a href="https://github.com/GXSZone/ClipboardX/releases/latest" style="display: inline-flex; align-items: center;"><img src="https://img.shields.io/github/v/release/GXSZone/ClipboardX?style=flat-square&amp;color=3B82F6" width="94" height="20" alt="Release" style="display: inline-block; vertical-align: middle;" /></a>
  <a href="https://github.com/GXSZone/ClipboardX/blob/main/LICENSE-MIT" style="display: inline-flex; align-items: center;"><img src="https://img.shields.io/badge/License-MIT-22C55E?style=flat-square" width="82" height="20" alt="License: MIT" style="display: inline-block; vertical-align: middle;" /></a>
  <a href="https://www.rust-lang.org/" style="display: inline-flex; align-items: center;"><img src="https://img.shields.io/badge/Rust-2024%20Edition-F59E0B?style=flat-square" width="114" height="20" alt="Rust" style="display: inline-block; vertical-align: middle;" /></a>
  <a href="https://github.com/GXSZone/ClipboardX/releases/latest" style="display: inline-flex; align-items: center;"><img src="https://img.shields.io/badge/Platform-Windows%20%7C%20macOS%20%7C%20Linux-A78BFA?style=flat-square" width="210" height="20" alt="Platforms" style="display: inline-block; vertical-align: middle;" /></a>
  <a href="https://linux.do/" style="display: inline-flex; align-items: center;"><img src="https://img.shields.io/badge/Community-LINUX%20DO-06B6D4?style=flat-square" width="138" height="20" alt="LINUX DO" style="display: inline-block; vertical-align: middle;" /></a>
</p>

[Official Website](https://clipboardx.pages.dev) · [Download Latest Release](https://github.com/GXSZone/ClipboardX/releases/latest) · [Watch Full 36s HD Launch Film (with Audio)](assets/screenshots/clipboardx-promo-en-preview.mp4)

<br />

<img src="assets/screenshots/promo-en.gif" width="840" alt="ClipboardX V2 Feature Reel" />

</div>

---

## Visual Showcase

| Dual-Pane Main Panel (Main V2 Light) | Liquid Optical Capsule & Focus-Safe Slim Paste |
| :---: | :---: |
| ![Dual-Pane Main Panel V2 Light](assets/screenshots/en-v2-01-dual-light.png) | ![Liquid Optical Capsule and Focus-Safe Slim Paste](assets/screenshots/en-v2-02-capsule-slim.png) |

| 5D Instant Search, Smart Cards & Color Loupe | 1:1 Image Preview, Offline OCR & Desktop Stickers |
| :---: | :---: |
| ![5D Instant Search and Pixel Color Loupe](assets/screenshots/en-v2-03-search-loupe.png) | ![1:1 Image Preview, Offline OCR and Desktop Stickers](assets/screenshots/en-v2-04-ocr-stickers.png) |

| Dual-Pane Batch Manager & Sequential Queue | Ephemeral LAN QR Drop & Client-Side E2EE Sync |
| :---: | :---: |
| ![Dual-Pane Batch Manager and Sequential Queue](assets/screenshots/en-v2-05-batch-queue.png) | ![Ephemeral LAN QR Drop and Client-Side E2EE Sync](assets/screenshots/en-v2-06-lan-sync.png) |

| Isolated Encrypted Vault & 2.2 MB Native RAM | One Dark Night Theme & Custom Tonal Palette |
| :---: | :---: |
| ![Isolated Encrypted Vault and 2.2 MB Native RAM](assets/screenshots/en-v2-07-vault-ram.png) | ![One Dark Night Theme and Custom Tonal Palette](assets/screenshots/en-v2-08-night-theme.png) |

---

## Core Features

- **Native Rust + GPUI rendering** — One process on every platform. In Appearance, choose Auto, CPU or GPU and restart. Auto favors hardware acceleration on high-refresh or high-density displays. The backends are Direct3D 11 on Windows, Metal on macOS and WGPU on Linux. Software rendering remains available.
- **Floating Panel ↔ Liquid Frosted Capsule & 5 Popup Positions**: Automatically glides into a `38×58` edge-docked glass capsule on blur, pulses softly on every new copy, pops back on hover, and supports edge-snapping drag; summons on the active cursor monitor across multi-display setups with **Auto Edge**, **Follow Cursor**, **Follow Input Caret**, **Screen Center**, or **Remember Last Position**, and presses `Ctrl + \` for `180ms` dual (`768×440`) ↔ compact (`336×440`) morphing.
- **Desktop Stickers (Pin to Screen)**: Pin any screenshot, text/code snippet, file list, or color swatch onto your desktop in independent borderless always-on-top floating windows (`Ctrl + T`, right-click menu, or preview button); supports drag-anywhere, wheel zoom (`50%–250%`), `Ctrl + Wheel` opacity (`30%–100%`), one-click copy/OCR, and configurable double-click close & default opacity.
- **Global Proportional UI Scale & Custom Palette**: Customize global UI scaling (`90%–150%` in 5% steps) so window geometry, fonts, row heights, and spacing scale together cleanly on HiDPI displays; pick any custom `#HEX` **Panel Surface** and **Accent Color** (plus curated low-saturation presets) with automatic WCAG contrast protection and 4-level borderless tonal derivation.
- **Smart Hybrid Hotkey & Direct Paste**: `Alt + V` (`Cmd + Shift + V` on macOS, plus optional Windows `Win + V` override) taps to toggle and holds to peek with OS auto-repeat suppression; click or press `Enter` to paste straight into your previous window, or hit `Ctrl + 1~9` for instant top-9 paste.
- **Sub-Millisecond Search, Classic Semantic Badges & Tiered Image Previews**: Combines FTS5 full-text, Chinese Pinyin, fuzzy, regex (`/pattern/`), and prefix filters (`type:image`, `app:chrome`); offers both minimal two-line rows and WCAG AA category-colored **Classic Badges**; renders dedicated previews for code, JSON, JWT, colors (WCAG / OKLCH), cleaned URLs, single local image files, and offline native/plugin OCR (WinRT, macOS Vision, RapidOCR ONNX / PP-OCRv4), using shared `256px` thumbnail caches for smooth browsing and on-demand full-resolution loading for dual-pane `1:1` inspection.
- **Decoupled Fast History, Encrypted Account Vault, E2EE Sync & In-Place Self-Updates**: Ultra-fast zero-keyring SQLite `history.db` + content-addressed CAS `.blob` storage paired with an isolated, mandatory master-passphrase encrypted `vault.db` (`Argon2id` + `XChaCha20-Poly1305` envelope + ChaCha20 page encryption, `PRAGMA temp_store = MEMORY`); supports `User → Tab → Pass → Enter` sequential auto-fill with clipboard restoration, dual-pane batch cleanup, on-demand zero-resident-port **LAN QR Drop**, client-side **E2EE WebDAV incremental sync**, read-only **Ditto (`Ditto.db`)** migration, `.cbx` portable archives, native Linux Wayland support, signed in-place updates (including paired Linux `.tar.gz` dual-binary atomic swaps), and offline-first zero-telemetry operation.

---

## Keyboard Shortcuts

| Shortcut | Action |
| :--- | :--- |
| `Alt + V` (`Cmd + Shift + V` on macOS) | Smart Hybrid summon / hide (tap to toggle, hold to peek) |
| `Ctrl + \` | `180ms` morph between `768×440` dual-pane and `336×440` compact view |
| `Ctrl + Alt + P` | Pause / resume clipboard monitoring |
| `Ctrl + Shift + G` (`Cmd + Shift + G` on macOS) | Advance sequential paste queue (auto-paste next queued clip) |
| `Enter` / Left-Click | Direct paste into previous window (**Auto-Fill** in Vault) |
| `Shift + Enter` | Paste plain text (or password only in Vault) |
| `Ctrl + Enter` (`Cmd + Enter` on macOS) | Copy selected item(s) only without auto-paste and dismiss panel |
| `Ctrl + 1` – `Ctrl + 9` | Direct-paste item #1 – #9 immediately |
| `Ctrl + T` (`Cmd + T` on macOS) | Pin selected item to screen as an always-on-top desktop sticker |
| `Ctrl + P` / `Ctrl + S` (`Cmd + P` / `Cmd + S` on macOS) | Pin selected item to top of list / toggle `★ Favorites` |
| `Esc` | Clear search query, press again to collapse to capsule/tray (or close active sticker) |

---

## Download

Pre-built binaries are available on [GitHub Releases](https://github.com/GXSZone/ClipboardX/releases/latest):

| Platform | Package |
| :--- | :--- |
| **Windows (x86_64)** | `clipboardx-windows-x86_64-setup.exe` (Installer) · `clipboardx-windows-x86_64-portable.zip` (Portable) |
| **macOS (Apple Silicon)** | `clipboardx-macos-aarch64.dmg` · `clipboardx-macos-aarch64.zip` |
| **macOS (Intel)** | `clipboardx-macos-x86_64.dmg` · `clipboardx-macos-x86_64.zip` |
| **Linux (x86_64)** | `clipboardx-linux-x86_64.AppImage` · `clipboardx-linux-x86_64.tar.gz` |
| **Linux (ARM64, pending release)** | `clipboardx-linux-aarch64.AppImage` · `clipboardx-linux-aarch64.tar.gz` |

> **First launch on macOS**: Releases are ad-hoc signed and not notarized by Apple. Gatekeeper may block both manual and Homebrew installations. Verify the source before following [Apple's security guidance](https://support.apple.com/en-us/102445). If macOS still reports the app is damaged and cannot be opened after verifying the download source, run once:
> ```bash
> xattr -dr com.apple.quarantine /Applications/ClipboardX.app
> ```

### Homebrew (macOS 13 or later, Apple Silicon and Intel)

This repository doubles as a Homebrew tap. Both casks select the right architecture automatically. Add the tap once, then choose one channel:

```bash
brew tap gxszone/clipboardx https://github.com/GXSZone/ClipboardX.git
```

| Channel | Install command |
| :--- | :--- |
| [Stable](Casks/clipboardx.rb) | `brew install --cask gxszone/clipboardx/clipboardx` |
| [Beta](Casks/clipboardx@beta.rb) | `brew install --cask gxszone/clipboardx/clipboardx@beta` |

Both channels share `ClipboardX.app` and local data, so they cannot coexist. To switch, back up your data, uninstall the current cask **without `--zap`**, then install the other one. Older versions may not read newer data. Homebrew does not change the in-app update channel. If you use the in-app updater, select the matching channel in **Settings → About**.

The examples below use the stable cask. For beta, replace `clipboardx` with `clipboardx@beta` but keep the tap name unchanged.

- **Upgrade**: Use the in-app updater or run `brew upgrade --cask --greedy clipboardx`.
- **Uninstall**: `brew uninstall --cask clipboardx` keeps local data and settings. If you enabled launch at login, turn it off in the app first.
- **Uninstall and clean up**: Use `brew uninstall --cask --zap clipboardx` instead. **Back up first**: this removes the login agent and moves `~/Library/Application Support/ClipboardX` (including the default clipboard history, vault and settings), caches and preferences to the Trash. Custom and portable data directories are left intact, but the pointer to custom storage is removed.
- **Remove the tap**: After uninstalling, run `brew untap gxszone/clipboardx` if you no longer need it.

---

## Architecture

ClipboardX uses a **25-crate layered architecture** with a strict DAG. Twenty-two crates enforce `#![forbid(unsafe_code)]`; all OS FFI lives strictly inside three mutually independent platform crates (`cbx-platform-{win,macos,linux}`) with shared per-OS `src/ffi/` foundations, zero lateral imports between fault-domain modules, and **zero `enigo` or `clipboard-rs` dependencies** (native Win32 single-lock clipboard & `SendInput`, macOS `NSPasteboard` & `CGEvent`, and Linux `dlopen` `libX11`/`libXtst` + pure-Rust `zbus` Wayland integration), backed by a single-writer `CoreEngineActor` publishing wait-free `ArcSwap` snapshots to `gpui-kit 0.13`.

| Crate | Responsibility |
| :--- | :--- |
| `cbx-domain` | Single source of truth (SSOT) for portable domain models, `PlatformCapabilities`, themes, geometry, window roles, shortcuts, `AppConfig`, and error contracts |
| `cbx-config` | Declarative CLI specs, `AppPaths` directory resolution and storage-location migration, atomic TOML `ConfigStore`, crash-safe atomic file writes, and bilingual i18n (`t!`) |
| `cbx-content` | Pure content analysis: streaming subtype inspection, color/URL/timestamp/JWT/Base64/syntax parsers, semantic and sensitive-data detection, layered preview redaction, text hygiene and transforms, word segmentation, pinyin, and the unwind parser bulkhead |
| `cbx-platform-shared` | Pure-safe platform foundation defining 8 orthogonal OS backend traits plus window identity types, shared anti-loopback, corruption healing, multi-DPI math, hotkey FSM, quirks, drag codecs, and privacy marker rules |
| `cbx-platform-win` | Isolated Windows native backend (`unsafe` boundary): Win32/DWM/OLE, non-null `HWND_MESSAGE` single-lock clipboard, `WH_KEYBOARD_LL`, `SendInput`, layered freeze-curtain transitions, and OLE drag-out |
| `cbx-platform-macos` | Isolated macOS native backend (`unsafe` boundary): AppKit/CoreGraphics/AX, `NSPasteboard`, `CGEvent` atomic paste, heterogeneous Retina scaling, full-screen Spaces overlay, and `NSDraggingSession` |
| `cbx-platform-linux` | Isolated Linux native backend (`unsafe` boundary): `dlopen` `libX11`/`libXrandr`/`libXFixes`/`libXtst`, XDND v5 drag-out, pure-Rust `ksni`/`zbus` tray & Wayland Portal shortcuts/EIS paste |
| `cbx-platform` | Pure-safe unified platform facade conditionally linking only the active OS crate (`PlatformBundle`, pre-paste target & SecureInput verification, autofill, and dynamic `QuirkEngine`) |
| `cbx-storage` | Decoupled SQLite `history.db` + LZ77/lossless-WebP CAS `.blob` store, mandatory passphrase-encrypted `vault.db`, policy-driven `OsSecretStore`, and streaming Ditto migration |
| `cbx-ocr` | Pure-safe asynchronous OCR dispatcher (WinRT / macOS Vision + Ed25519/SHA-256 verified isolated child-process plugin pool) |
| `cbx-updater` | Cross-platform self-updater: Ed25519 manifest verification, bounded streaming SHA-256 download, SemVer 2.0 ordering, and atomic swap/rollback (`renamex_np` on macOS) |
| `cbx-sync` | On-demand zero-resident-port LAN QR instant drop and client-side `Argon2id + XChaCha20-Poly1305` E2EE WebDAV incremental `sync_oplog` synchronization |
| `cbx-engine` | SoA `HotIndex`, 5-dimensional hybrid search (FTS5, Pinyin, fuzzy, regex, tags), `.cbx` archives, and single-writer `CoreEngineActor` |
| `cbx-shell-fsm` | Pure functional window-shell state machine, focus arbitration, hover-triangle geometry, and sequential paste queue (zero UI dependency) |
| `cbx-ipc` | Typed in-process host ports and boundary data types (`host`) |
| `cbx-client` | UI-side `Host` handle: every view reaches the host through typed capability ports from `cbx-ipc::host` |
| `cbx-ui-primitives` | Lean `gpui-kit` visual primitives, cached tonal palettes, local SVG icons, spring motion tokens, and proportional `UiScale` |
| `cbx-host` | The single host: `AppRuntime`, config persistence, supervised background workers, CLI parsing and one-shot operations, single-instance launch, and Clean-Room relaunch |
| `cbx-ui-core` | Shared UI ports/types, focus driver, GPUI platform bridge, formatting helpers, and deterministic test helpers |
| `cbx-ui-vault` | Password-isolated account vault UI (unlock panel, list pane, detail editor) |
| `cbx-ui-history` | Clipboard history panel, list/preview renderers, batch manager, undo, tag/group overlays, and preview loaders |
| `cbx-ui-settings` | Settings center tabs and cards (appearance, hotkeys, privacy, OCR, storage, sync, release notes, vault settings) |
| `cbx-ui-shell` | GPUI window shell coordinator, capsule morphing, hover preview, context popup, tray menu, smoke test, and startup/CLI dispatch |
| `cbx-app` | Thin composition root building the single `clipboardx` binary (zero `rusqlite`, zero `target_os`) |

---

## Build & Run

```bash
# Run the desktop application
cargo run -p cbx-app

# Run all workspace checks, linter, and tests
cargo check --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

---

## License

Licensed under the [MIT License](LICENSE-MIT).
