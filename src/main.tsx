import React from "react";
import ReactDOM from "react-dom/client";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { Dock } from "./dock/Dock";
import { AppearanceRoot } from "./lib/appearance";
import { PickerRoot } from "./picker/PickerRoot";
import { PopoverRoot } from "./popover/PopoverRoot";
import { PreviewRoot } from "./previews/PreviewRoot";
import { SettingsRoot } from "./settings/SettingsRoot";
import "./styles/tokens.css";
import "./styles/themes.css";
import "./styles/global.css";
import "./styles/appearance.css";

function windowLabel(): string {
  try {
    return getCurrentWindow().label;
  } catch {
    return "dock"; // a plain browser on the Vite dev server (no Tauri)
  }
}

/** Dev-only mock mode: `?mock=1` in the URL, or VITE_MOCK=1 for the Tauri window (its URL is fixed). */
function mockRequested(): boolean {
  return new URLSearchParams(location.search).get("mock") === "1" || import.meta.env.VITE_MOCK === "1";
}

async function main() {
  const label = windowLabel();
  let root: React.ReactNode;
  if (label === "popover") {
    root = <PopoverRoot />;
  } else if (label === "settings") {
    root = <SettingsRoot />;
  } else if (label === "picker") {
    root = <PickerRoot />;
  } else if (label === "preview") {
    root = <PreviewRoot />;
  } else {
    let mockData: Record<string, unknown> | undefined;
    // Mock mode is dev-only: `import.meta.env.DEV` is false in builds, so this dynamic import (and
    // the mock clock below) never runs there. The picker window imports the fixtures statically
    // for its tile previews, so they are in the bundle anyway.
    if (import.meta.env.DEV && mockRequested()) {
      const [fixtures, ticker, format] = await Promise.all([
        import("./test/fixtures"),
        import("./lib/ticker"),
        import("./lib/format"),
      ]);
      // Reproduce the reference exactly: its clock, and US formatting ("Oct 11", "PM").
      format.setFormatLocale("en-US");
      ticker.freezeMinute(fixtures.MOCK_NOW);
      mockData = fixtures.mockData;
    }
    root = <Dock mockData={mockData} />;
  }
  // Every window follows the dock's appearance (data-edge, data-size, data-shape, data-style and
  // --size-factor on <html>, and useAppearance).
  ReactDOM.createRoot(document.getElementById("root") as HTMLElement).render(
    <React.StrictMode>
      <AppearanceRoot>{root}</AppearanceRoot>
    </React.StrictMode>,
  );
}

void main();
