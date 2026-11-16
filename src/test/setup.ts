import "@testing-library/jest-dom/vitest";
import { cleanup } from "@testing-library/react";
import { afterEach } from "vitest";
import { setFormatLocale } from "../lib/format";

// Tile text is formatted with the system locale; pin it so tests read the same on any machine.
setFormatLocale("en-US");

// Vitest globals are off, so Testing Library cannot register its own auto-cleanup.
afterEach(() => cleanup());
