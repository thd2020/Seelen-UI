import type { UserAppWindow, WegWindowCycleTrigger } from "@seelen-ui/lib/types";

/**
 * Returns whether clicking a multi-window dock item should cycle its windows
 * (`true`) or open the window preview popup (`false`).
 *
 * Defaults to `"Click"` (bare click cycles, Ctrl+click shows preview).
 */
export function shouldCycleWindowsOnClick(
  ctrlKey: boolean,
  trigger: WegWindowCycleTrigger | undefined,
): boolean {
  return trigger === "CtrlClick" ? ctrlKey : !ctrlKey;
}

/**
 * Chooses which open window of a dock item to focus next when cycling.
 *
 * If one of the item's windows is currently active (or was just cycled to), picks the
 * next window in dock order wrapping around. Otherwise picks the most recently
 * foregrounded window so clicking an unfocused app returns to its last active window.
 */
export function pickNextWindowToFocus<T extends Pick<UserAppWindow, "id" | "lastForegroundAt">>(
  windows: readonly T[],
  activeId: string | null | undefined,
  rapidLastCycledId?: string | null,
): T | null {
  if (windows.length === 0) return null;
  if (windows.length === 1) return windows[0]!;

  const effectiveCurrent = activeId && windows.some((w) => w.id === activeId)
    ? activeId
    : rapidLastCycledId && windows.some((w) => w.id === rapidLastCycledId)
    ? rapidLastCycledId
    : null;

  if (effectiveCurrent !== null) {
    const idx = windows.findIndex((w) => w.id === effectiveCurrent);
    if (idx !== -1) {
      return windows[(idx + 1) % windows.length]!;
    }
  }

  let best = windows[0]!;
  for (let i = 1; i < windows.length; i++) {
    const candidate = windows[i]!;
    if (candidate.lastForegroundAt > best.lastForegroundAt) {
      best = candidate;
    }
  }
  return best;
}
