# Kanso Roadmap

**Kanso** is a lightweight, zero-registry, policy-compliant **Windows 10/11 desktop customization framework** built in Rust on native **Direct3D 11 + Direct2D + DirectWrite + DirectComposition**.

```mermaid
flowchart LR
    P1["Phase 1: Core & Zero-Registry Win32 (Done)"] --> P2["Phase 2: Native D3D11/D2D Engine & HLSL Liquid Glass (Current)"]
    P2 --> P3["Phase 3: Declarative Dotfiles, Hot-Reload & Kanso Studio"]
    P3 --> P4["Phase 4: Dynamic Notch, Global DWM Styler & App Theme Sync"]
```

---

## Phase 1 — Core Workspace, Win32 Shell & Guardrails (`v0.1–v0.2` · Completed)
- [x] Modular Cargo workspace (`kanso-core`, `kanso-win32`, `kanso-taskbar`) with strict zero-registry discipline enforced by `scripts/check-registry-guard.ps1` and GitHub Actions CI.
- [x] Pure in-memory native taskbar hiding (`Shell_TrayWnd`), work-area reservation (`SPI_SETWORKAREA` + `SPIF_SENDCHANGE`), and automatic crash/Ctrl+C/quit restoration.
- [x] `64×64` premultiplied-alpha supersampled icon extraction across Win32, `.lnk` shortcuts, and UWP `ApplicationFrameHost` windows.
- [x] Drag-to-reorder with `%LOCALAPPDATA%\Kanso\taskbar_order.txt` persistence (and automatic legacy `%LOCALAPPDATA%\LappyTools` migration), global `Win+1..0` hook, auto-hide proximity controller, and screenshot privacy toggle.

---

## Phase 2 — Ultra-Lightweight Native Renderer & HLSL Liquid Glass (`v0.3` · Completed)
- [x] **Archived Heavy Prototype**: Moved the earlier Rune + `wgpu` DX12 prototype into standalone `legacy/lappy-taskbar/`.
- [x] **Native `kanso-ui` Engine**: Direct3D 11 + Direct2D + DirectWrite + DirectComposition + `taffy` flexbox layout with `WM_NCHITTEST` click-through islands, native Win32 popup menus, and system tray support.
- [x] **D3D11 HLSL Liquid Glass Shader**: Real-time Snell curved bevel refraction, RGB chromatic dispersion, backdrop vibrancy boost, 360° Fresnel caustics, and full `GlassParams` parity.
- [x] **Spring Pop-Out Transitions & Tooltips**: Damped spring slide/fade animations, hover tooltip pills with `Win+1..0` shortcut badges, and **`1.79 MB`** release binary / **`~23–37 MB`** resident RAM.

---

## Phase 3 — Declarative Dotfiles & On-Demand Studio (`v0.4` · Planned)
- [ ] **Declarative Config (`~/.config/kanso/*.toml`)**: Hot-reloaded `config.toml`, `theme.toml`, and `bar.toml` with `ReadDirectoryChangesW`.
- [ ] **Precompiled HLSL Bytecode**: Compile Liquid Glass shaders at build time to remove runtime `d3dcompiler_47.dll` RAM overhead.
- [ ] **On-Demand `kanso-studio`**: Lightweight native GUI settings & live preview app that exits cleanly (`0 MB` idle when closed).

---

## Phase 4 — Dynamic Notch, Global DWM Theming & Multi-Monitor (`v0.5+` · Planned)
- [x] **Dynamic Notch / Island (`kanso-notch`)**: Top-center morphing MacBook Notch & Floating Island pill with faded click-through top-bezel indicator, `Win + A` shortcut, dedicated WinRT `GSMTC` Now Playing media controls, system telemetry strip, fullscreen auto-hide, and Kanso Studio tab. (Upcoming Step 2: local File Shelf, clipboard history, and Volume/Charging OSD pills.)
- [ ] **Global DWM Window Styler & Optional Tiling (`kanso-wm`)**: Zero-injection `DwmSetWindowAttribute` borders, titlebars, corners, Mica/Acrylic, and optional BSP tiling/workspaces across all Windows apps.
- [ ] **Wallpaper Palette & Safe App Theme Sync (`kanso-sync`)**: OKLCH palette extraction syncing Windows Terminal, VS Code, Zen/Firefox, and user templates, plus multi-monitor secondary bars.
