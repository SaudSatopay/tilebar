# Tilebar architecture

This is a tour of how Tilebar is put together: what runs where, how data gets from Windows to a tile, and the rules I hold the code to.

## The big picture

```
┌──────────────────────────────── tilebar.exe ────────────────────────────────┐
│                                                                             │
│  Rust core (Tauri 2)                         WebView2 windows (React 19)    │
│  ┌───────────────┐   typed events +          ┌──────────────────────────┐   │
│  │ services/     │── snapshot store ───────▶ │ dock      (the bar)      │   │
│  │  audio, media │                           │ popover   (tile details) │   │
│  │  battery, ... │ ◀── commands (invoke) ─── │ picker    (widgets)      │   │
│  ├───────────────┤                           │ settings                 │   │
│  │ shell/        │                           │ preview   (thumbnails)   │   │
│  │  appbar, glass│                           └──────────────────────────┘   │
│  │  taskbar, ... │                                                          │
│  └───────────────┘                                                          │
└─────────────────────────────────────────────────────────────────────────────┘
          │ spawns
          ▼
   tilebar.exe --watchdog   (restores the taskbar if the main process dies)
```

There are two processes. The main one runs the dock. The second is the same exe started with `--watchdog`: it waits on the main process and, if that process exits without a clean shutdown, puts the taskbar back exactly as it was. That's what keeps a crash or a Task Manager kill from leaving you with no taskbar.

## Rust core (`src-tauri/src`)

### `shell/`: everything that touches the Windows shell

| Module | Job |
|---|---|
| `appbar.rs` | Registers the dock as an AppBar so Windows reserves its band (maximized windows stop above it), for the bottom or the top edge. |
| `taskbar.rs` | Hides the taskbar on start and restores it on quit. A guard hook (`EVENT_OBJECT_SHOW`) re-hides the trays when Explorer tries to bring them back. The original state is saved in the config before anything changes. |
| `watchdog.rs` | The `--watchdog` process and the stale-state restore at the next start. |
| `fullscreen.rs` | Hides the dock while an app covers the whole monitor (games, video, presentations). |
| `dock_window.rs`, `geometry.rs` | The dock window itself: non-activating, topmost, sized to its content for each size and shape. |
| `glass/` | The refracting glass (see below). |
| `tray.rs` | The tray button: briefly shows the hidden tray, invokes its "Show hidden icons" button through UI Automation, then moves the panel above the dock. |
| `thumbs.rs` | DWM live thumbnails for the hover previews. |
| `minanim.rs` | The dock-drawn minimize animation. It's behind a gate (`GATE_GO`) until it can start within one frame. |
| `locale.rs`, `idle.rs`, `keys.rs`, … | Small helpers: 12/24-hour detection, user idle time, hotkeys. |

### The glass (`shell/glass/`)

The dock window is transparent, and the glass is drawn *inside the same window, below the web layer*, with a DirectComposition visual (`CreateTargetForHwnd` with `topmost = FALSE`). Above it the WebView2 draws the tiles.

- **`capture.rs`** captures the dock's monitor with Windows.Graphics.Capture. The dock window is excluded from capture (`WDA_EXCLUDEFROMCAPTURE`), so the capture shows what's *behind* the dock. That's also why screenshots never show the glass.
- **`scheduler.rs`** decides when to draw. Frames whose dirty rectangles don't touch the dock are dropped for about 85 µs of CPU each. While the backdrop keeps moving, the glass holds its last image and catches up 150 ms after it settles (at most once a second if it never does). Each present costs a DWM stall, and drawing live would blow the CPU budget.
- **`render.rs`** and **`shader.hlsl`** do three full-screen-triangle passes (blur, refraction at the rim, tint) over the dock-sized crop.

If anything fails (device lost, capture unavailable) the dock falls back to a CSS tint.

### `services/`: one per data source

Each service implements a small `Service` trait (`start`, `stop`) and publishes a typed state struct on its own event (`widget:audio`, `widget:media`, …). Services know nothing about the UI.

| Service | Source |
|---|---|
| `audio.rs` | Core Audio endpoint volume and default-device changes |
| `media.rs` | Windows media session (now playing, cover art, transport) |
| `battery.rs` | Power status |
| `radios.rs` | Wi-Fi and Bluetooth radios |
| `screentime/` | Foreground-app tracker with idle rules, stored in SQLite (`tracker.rs`, `store.rs`) |
| `weather.rs` | [Open-Meteo](https://open-meteo.com), with location from Windows or a typed city |
| `claude/` | Claude plan usage, read with the local Claude Code sign-in; keeps that sign-in renewed (below) |

`apps/` is the running-window list: enumerate, filter (`eligibility.rs`), group by app, read pinned apps and extract icons.

### State to the UI: events plus snapshots (`emit.rs`)

`ChangeEmitter` publishes a value only when it differs from the last one. Under one lock it records the value in a `SnapshotStore`, then emits the event. A window that opens later asks for the snapshot with the `snapshot` command, so it never has to wait for the next change. On the front end, `useWidgetState(event)` subscribes and fetches the snapshot.

The dock's appearance (edge, size, shape, style, clock) works the same way, as one `dock:appearance` event. Rust code that reacts to it (placement, glass, previews) subscribes through `appearance::subscribe`.

### Config (`config.rs`)

`%APPDATA%\Tilebar\config.json` holds the layout (the ordered list of widget ids), the appearance, per-widget settings and the saved taskbar state. It is versioned and migrated on load (v1 to v2 adds the tray tile), and an invalid layout is repaired, never rejected. Logs go to `%APPDATA%\Tilebar\logs`, and cached icons and cover art to `%APPDATA%\Tilebar\cache`, served to the web layer through the `dockimg://` scheme.

### Claude sign-in renewal (`services/claude/`)

The usage tile reads the same sign-in Claude Code uses. When that sign-in has been expired for at least two minutes, Tilebar renews it with the refresh token and writes the new tokens back, so the tile keeps working when Claude Code isn't running:

- **Byte-preserving patch.** Only `accessToken`, `refreshToken` and `expiresAt` change; every other byte of the file stays as it was.
- **Atomic swap.** The file is replaced in one step (`ReplaceFileW`).
- **Defers to Claude Code.** If Claude Code refreshed in the meantime (the file holds a different refresh token), Tilebar uses that and never overwrites it.
- **Single flight.** One renewal at a time, across restarts too, with a backoff of 1, 5 and 30 minutes.
- **No tokens in logs.** No token or token-like string is ever logged.

## Front end (`src/`)

- `main.tsx` picks the root by window label: `dock`, `popover`, `picker`, `settings` or `preview`. Every root is wrapped in `AppearanceRoot`, which mirrors the appearance onto `<html>` (`data-size`, `data-style`, `--size-factor`, …) for CSS.
- `widgets/<id>/` holds one folder per widget: a `Tile`, an optional `Popover`, its types (generated from Rust with ts-rs) and its registry entry (`widgets/registry.ts`). Adding a widget means adding a folder and a Rust service.
- `dock/` holds the bar, edit-mode reordering (`useReorder`), drag-to-edge (`useEdgeDrag`) and the tile rectangles the glass uses (`useGlassTiles`).
- `styles/` holds design tokens and the three themes. Sizes are one uniform CSS zoom (52, 60 or 70 px tall).

## Rules the code is held to

1. **Never strand the user.** The taskbar comes back on quit, on crash (watchdog), on the next start after anything unclean, and on Explorer restarts.
2. **Idle means idle.** Less than 0.5% CPU and 200 MB, measured with `scripts/measure-idle.ps1`. No polling where an event exists.
3. **Never steal focus.** The dock and its popovers are non-activating windows.
4. **No telemetry.** Nothing leaves the machine except the one call a tile needs.
5. **Nothing permanent.** Windows settings are restored exactly; Tilebar never leaves them changed.

## Testing

- **Rust unit tests** (`cargo test`): placement geometry, window eligibility and grouping, screen-time rules, config migration, usage parsing, credential patching and backoff, glass frame-skip decisions, preview layout.
- **Vitest + Testing Library** (`pnpm vitest run`): every tile in its normal, empty and error states, the picker, edit mode, sizes, styles, and a test that fails on hard-coded colours in tiles.
- **Manual OS checks** before a release: hide and restore, a kill from Task Manager, Explorer restarts, fullscreen apps, 100% and 150% scaling, and sleep/resume.

Comments in the code that cite "spec §N" refer to my original design notes, which aren't part of this repository.
