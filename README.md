<div align="center">

<img src="docs/media/banner.png" alt="The word TASKBAR struck through by the Tilebar dock, corrected in red to Tilebar" width="100%">

### The Windows 11 taskbar, replaced.

A glass dock of live widgets: your apps, what's playing, your volume, your day, the weather and your Claude usage, in one bar that idles at 0.095% CPU.

[![Latest release](https://img.shields.io/github/v/release/SaudSatopay/tilebar?style=flat-square&color=6d5dfc)](https://github.com/SaudSatopay/tilebar/releases/latest)
[![License: MIT](https://img.shields.io/badge/license-MIT-22c55e?style=flat-square)](LICENSE)
![Windows 11](https://img.shields.io/badge/Windows-11-0078d4?style=flat-square&logo=windows11&logoColor=white)
![Tauri 2](https://img.shields.io/badge/Tauri-2-24c8db?style=flat-square&logo=tauri&logoColor=white)
![Rust](https://img.shields.io/badge/Rust-2024-b7410e?style=flat-square&logo=rust&logoColor=white)
![React 19](https://img.shields.io/badge/React-19-61dafb?style=flat-square&logo=react&logoColor=black)

[**Download for Windows 11**](https://github.com/SaudSatopay/tilebar/releases/latest) · [Features](#features) · [Widgets](#widgets) · [Performance](#performance) · [Build from source](#build-from-source) · [Architecture](docs/ARCHITECTURE.md)

</div>

## Why

The Windows taskbar is a launcher with a clock, sitting on the strip of screen you look at most. Tilebar puts that strip to work: live tiles for the things you check all day, with the taskbar's real job (Start, launching, switching, minimizing) still in the middle.

You can leave it running all day. It idles at 0.095% CPU, steps aside for fullscreen games and video, and if it ever crashes, a watchdog brings the Windows taskbar back in 0.3 s.

<img src="docs/media/styles.png" alt="Tilebar in Glass, Solid black and Solid white styles" width="100%">

> Glass, Solid black and Solid white. Screenshots show the glass style's solid tint: the refracting glass hides itself from screen captures (that's how it can capture the desktop behind it), so you'll have to see it on your own screen.

## Features

| | |
|---|---|
| **Real taskbar replacement** | Hides the Windows taskbar and reserves its own band, so maximized windows stop above the dock. Start, pinned apps, running apps and a dot under each one. |
| **Refracting glass** | The dock bends and blurs what's behind it on the GPU (Windows Graphics Capture + a Direct3D shader under the web layer). It only redraws when the backdrop changes near the dock. |
| **Widget picker** | Add, remove and drag tiles to reorder them. The dock goes into edit mode while the picker is open. |
| **Make it yours** | Bottom or top edge (drag it there), pill or full width, three sizes, Glass / Solid black / Solid white, 12- or 24-hour clock. |
| **Window previews** | Hover an app to see live thumbnails of its windows. Click one to switch to it, or close it from the card. |
| **Tray button** | Opens Windows' own hidden-icons panel right above the dock, so nothing in the tray is out of reach. |
| **Gets out of the way** | Hides while a fullscreen game or video covers the screen, and never steals focus. |
| **Never strands you** | A small watchdog process puts the taskbar back if the dock crashes or is killed, measured at 0.3 s. |
| **Private by default** | No telemetry, no accounts. The only network calls are the weather and, if you use it, your Claude plan usage. |

### Three sizes

<img src="docs/media/sizes.png" alt="Tilebar in small, medium and large sizes" width="100%">

### Pill or full width

<img src="docs/media/full-width.png" alt="Tilebar as a full-width bar" width="100%">

## Widgets

| Widget | What it shows | Click |
|---|---|---|
| **Apps** | Start, your pinned apps and everything running | Launch, switch, minimize; hover for previews |
| **Now Playing** | Cover art of whatever is playing (any app using Windows media controls) | Play/pause and skip |
| **Audio Output** | Device name, volume slider, mute | Drag or scroll to change volume |
| **Quick Toggles** | Wi-Fi and Bluetooth | Toggle; chevron opens Windows settings |
| **Day Progress** | A dot grid filling up through the day | – |
| **Screen Time** | Today's active time with hourly bars | Top apps today |
| **Claude Usage** | Session and weekly usage of your Claude plan, reset times, most-used model | Details, last updated |
| **Clock & Weather** | Weekday, date, time and the local weather ([Open-Meteo](https://open-meteo.com)) | Notification center |
| **Battery** | Level and charging state (hides itself on desktops) | Battery settings |
| **Tray** | The hidden tray icons | Opens the icons panel |

## Performance

Measured on the 0.2 release build (Windows 11, 12 logical cores, glass on):

| | Budget | Measured |
|---|---|---|
| Idle CPU (5-minute average) | < 0.5% | **0.095%** |
| Memory (dock + all WebView2 processes) | < 200 MB | **168 MB** |
| Launch to visible | < 1.5 s | **~1.1 s** |
| Installer | < 15 MB | **5 MB** |
| Taskbar back after a crash | ~1 s | **0.3 s** |

Services only wake when there is something to show, the apps list is event-driven, and the glass holds its last frame while the backdrop is moving, catching up once it settles.

## Install

1. Download the `.msi` from the [latest release](https://github.com/SaudSatopay/tilebar/releases/latest).
2. Run it. The installer isn't code-signed yet, so Windows SmartScreen may ask you to confirm (**More info → Run anyway**).
3. Start **Tilebar** from the Start menu. Right-click the dock for **Settings…**, **Widgets…** and **Restore taskbar & quit**.

Requires Windows 11 with the WebView2 runtime (included with Windows 11). Launch at login is a switch in Settings.

## Build from source

You'll need [Rust](https://rustup.rs) (stable, MSVC toolchain), [Node.js](https://nodejs.org) 20+, [pnpm](https://pnpm.io) and the [Tauri prerequisites for Windows](https://v2.tauri.app/start/prerequisites/).

```powershell
git clone https://github.com/SaudSatopay/tilebar.git
cd tilebar
pnpm install
pnpm tauri dev      # run it (this hides your taskbar while it runs)
pnpm tauri build    # MSI in src-tauri/target/release/bundle/msi
```

Tests:

```powershell
cargo test --manifest-path src-tauri/Cargo.toml
pnpm vitest run
```

If a dev session is ever killed so hard that the taskbar stays hidden, start Tilebar again: it notices the unclean exit and restores the taskbar, and **Restore taskbar & quit** from the right-click menu brings it back for good.

## How it works

A Rust core ([Tauri 2](https://v2.tauri.app) and the [`windows`](https://github.com/microsoft/windows-rs) crate) owns everything that touches the shell: the AppBar band, hiding the taskbar, fullscreen detection, the window list, the glass renderer and the watchdog. Each data source is a small service that publishes typed state only when it changes. A React 19 front end draws the dock, popovers, the picker and Settings in WebView2 windows, with TypeScript types generated from the Rust structs so the two sides can't drift.

The full tour is in [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## Roadmap

- A minimize animation that flies windows into their dock icons (built, waiting on a faster thumbnail path so it starts within one frame)
- More widgets and glass tints
- Multi-monitor docks
- A signed installer

## Contributing

Issues and pull requests are welcome. Please run both test suites before sending a PR, and keep new UI on the design tokens in `src/styles/tokens.css` (a test fails on hard-coded colours in tiles).

## License

[MIT](LICENSE) © 2026 Saud Satopay
