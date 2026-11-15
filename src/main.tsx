import React from "react";
import ReactDOM from "react-dom/client";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { Dock } from "./Dock";
import { PopoverRoot } from "./PopoverRoot";
import { SettingsRoot } from "./SettingsRoot";
import "./styles/tokens.css";
import "./styles/global.css";

const label = getCurrentWindow().label;
const Root = label === "popover" ? PopoverRoot : label === "settings" ? SettingsRoot : Dock;

ReactDOM.createRoot(document.getElementById("root") as HTMLElement).render(
  <React.StrictMode>
    <Root />
  </React.StrictMode>,
);
