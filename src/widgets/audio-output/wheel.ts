/** Wheel units per volume step: one mouse notch ([`wheelUnits`]). */
export const WHEEL_UNITS_PER_STEP = 100;

/**
 * Accumulates wheel `deltaY` and turns it into whole volume steps, so a mouse notch is exactly
 * one step while a precision touchpad's stream of small deltas moves the volume proportionally
 * instead of one step per event. A change of direction drops the leftover from the other way.
 * Returns the new accumulator and the steps to apply (positive = scrolled down = volume down).
 */
export function wheelSteps(acc: number, deltaY: number): { acc: number; steps: number } {
  if (deltaY === 0 || !Number.isFinite(deltaY)) return { acc, steps: 0 };
  const start = Math.sign(acc) === -Math.sign(deltaY) ? 0 : acc;
  const total = start + deltaY;
  const steps = Math.trunc(total / WHEEL_UNITS_PER_STEP) || 0; // `|| 0`: no -0
  return { acc: total - steps * WHEEL_UNITS_PER_STEP, steps };
}

/** Win32 wheel delta of one notch (`WHEEL_DELTA`). */
const WHEEL_DELTA = 120;

/**
 * An event's scroll in wheel units (100 per notch, for [`wheelSteps`]). WebView2's `deltaY`
 * scales with Windows' "lines per notch" setting (100 at the default 3 lines, 333 at 10), while
 * the non-standard `wheelDeltaY` is the raw Win32 delta: 120 per notch whatever the setting,
 * fractions of it from a touchpad. Uses that when the event has it.
 */
export function wheelUnits(deltaY: number, wheelDeltaY?: number): number {
  if (typeof wheelDeltaY === 'number' && Number.isFinite(wheelDeltaY) && wheelDeltaY !== 0) {
    return (-wheelDeltaY * WHEEL_UNITS_PER_STEP) / WHEEL_DELTA;
  }
  return deltaY;
}
