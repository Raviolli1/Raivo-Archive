/**
 * Helpers for reading, formatting, and parsing values bound to `<input type="number">`.
 *
 * In Svelte 5, `<input type="number" bind:value={...}>` coerces values to `number | null`
 * (`null` when empty/cleared, `number` when numeric). These helpers avoid calling `.trim()`
 * on non-string values while preserving `0` as a valid value.
 */
export type NumericInputValue = number | string | null | undefined;

export interface NumericBounds {
  min?: number;
  max?: number;
}

/** Returns `true` when the input holds a finite number (including `0`) or a non-blank string. */
export function hasNumericInput(val: NumericInputValue): boolean {
  if (val === null || val === undefined) {
    return false;
  }
  if (typeof val === 'number') {
    return Number.isFinite(val);
  }
  return val.trim().length > 0;
}

/** Formats a numeric input value for UI labels, returning `''` when empty or non-finite. */
export function formatNumericInput(val: NumericInputValue): string {
  if (val === null || val === undefined) {
    return '';
  }
  if (typeof val === 'number') {
    return Number.isFinite(val) ? String(val) : '';
  }
  return val.trim();
}

function parseFiniteNumber(val: NumericInputValue): number | null {
  if (val === null || val === undefined) {
    return null;
  }
  if (typeof val === 'number') {
    return Number.isFinite(val) ? val : null;
  }
  const trimmed = val.trim();
  if (!trimmed) {
    return null;
  }
  const parsed = Number(trimmed);
  return Number.isFinite(parsed) ? parsed : null;
}

/**
 * Parses an optional integer from a `number | string | null | undefined` binding.
 * Truncates fractional digits toward zero (matching `parseInt` and `Math.floor` for >= 0)
 * and returns `null` when empty, non-finite, malformed, or outside optional bounds.
 */
export function parseOptionalInt(
  val: NumericInputValue,
  opts?: NumericBounds
): number | null {
  const num = parseFiniteNumber(val);
  if (num === null) {
    return null;
  }
  const intVal = Math.trunc(num);
  if (opts?.min !== undefined && intVal < opts.min) {
    return null;
  }
  if (opts?.max !== undefined && intVal > opts.max) {
    return null;
  }
  // Avoid returning -0 for values like -0.5 or "-0"
  return intVal === 0 ? 0 : intVal;
}

/**
 * Parses an optional floating-point number from a `number | string | null | undefined` binding.
 * Returns `null` when empty, non-finite, malformed, or outside optional bounds.
 */
export function parseOptionalFloat(
  val: NumericInputValue,
  opts?: NumericBounds
): number | null {
  const num = parseFiniteNumber(val);
  if (num === null) {
    return null;
  }
  if (opts?.min !== undefined && num < opts.min) {
    return null;
  }
  if (opts?.max !== undefined && num > opts.max) {
    return null;
  }
  return num === 0 ? 0 : num;
}
