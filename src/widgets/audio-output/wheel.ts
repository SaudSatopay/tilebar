/** Wheel units per volume step: one mouse notch in WebView2. */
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
