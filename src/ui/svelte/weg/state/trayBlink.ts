import type { SysTrayIcon, UserAppWindow } from "@seelen-ui/lib/types";
import type { AppOrFileWegItem } from "../types.ts";

/**
 * Executables whose non-blinking tray icons do not restore a main window on left-click
 * (Windows shell icons, browser background-app menus, or apps requiring double-click).
 */
const NON_RESTORABLE_TRAY_EXES = new Set([
  "explorer.exe",
  "chrome.exe",
  "msedge.exe",
  "brave.exe",
  "opera.exe",
  "vivaldi.exe",
  "outlook.exe",
  "taskmgr.exe",
]);

export function isShortcutPath(path?: string | null): boolean {
  return path?.trim().toLowerCase().endsWith(".lnk") ?? false;
}

function collectCandidatePaths(
  item: Pick<AppOrFileWegItem, "path" | "relaunch">,
  windows: Pick<UserAppWindow, "process">[],
  resolvedTargetPath?: string | null,
): Set<string> {
  const candidates = new Set<string>();
  const addPath = (path?: string | null) => {
    const normalized = path?.trim().toLowerCase();
    if (normalized) {
      candidates.add(normalized);
    }
  };
  addPath(item.path);
  addPath(item.relaunch?.command);
  addPath(resolvedTargetPath);
  for (const win of windows) {
    addPath(win.process.path);
  }
  return candidates;
}

function isPackagedAppItem(
  item: Pick<AppOrFileWegItem, "path" | "umid" | "relaunch">,
): boolean {
  const pathLower = item.path.trim().toLowerCase();
  if (pathLower.includes("\\windowsapps\\") || pathLower.includes("/windowsapps/")) {
    return true;
  }
  return !item.relaunch && Boolean(item.umid?.includes("!"));
}

function exeBaseName(pathLower: string): string {
  const sep = Math.max(pathLower.lastIndexOf("\\"), pathLower.lastIndexOf("/"));
  return sep >= 0 ? pathLower.slice(sep + 1) : pathLower;
}

export function matchBlinkingTrayIcon<T extends Pick<SysTrayIcon, "isBlinking" | "executablePath">>(
  item: Pick<AppOrFileWegItem, "path" | "relaunch">,
  windows: Pick<UserAppWindow, "process">[],
  icons: readonly T[],
  resolvedTargetPath?: string | null,
): T | null {
  const candidates = collectCandidatePaths(item, windows, resolvedTargetPath);
  if (candidates.size === 0) {
    return null;
  }
  return (
    icons.find(
      (icon) => icon.isBlinking && candidates.has(icon.executablePath.trim().toLowerCase()),
    ) ?? null
  );
}

/**
 * Matches a live tray icon that should be left-clicked instead of launching a new process when
 * the dock item has no open windows. Prefers blinking icons, then falls back to visible operable
 * desktop-app tray icons (excluding MSIX packages, Windows Explorer shell icons, and browsers).
 */
export function matchRestorableTrayIcon<
  T extends Pick<
    SysTrayIcon,
    "isBlinking" | "isVisible" | "executablePath" | "windowHandle" | "uid" | "callbackMessage"
  >,
>(
  item: Pick<AppOrFileWegItem, "path" | "umid" | "relaunch">,
  windows: Pick<UserAppWindow, "process">[],
  icons: readonly T[],
  resolvedTargetPath?: string | null,
): T | null {
  const isOperable = (icon: T) => icon.windowHandle != null && icon.uid != null && icon.callbackMessage != null;

  const candidates = collectCandidatePaths(item, windows, resolvedTargetPath);
  if (candidates.size === 0) {
    return null;
  }

  const blinking = icons.find(
    (icon) =>
      icon.isBlinking &&
      isOperable(icon) &&
      candidates.has(icon.executablePath.trim().toLowerCase()),
  );
  if (blinking) {
    return blinking;
  }

  if (windows.length > 0 || isPackagedAppItem(item)) {
    return null;
  }

  return (
    icons.find((icon) => {
      if (!icon.isVisible || !isOperable(icon)) {
        return false;
      }
      const exe = icon.executablePath.trim().toLowerCase();
      return !NON_RESTORABLE_TRAY_EXES.has(exeBaseName(exe)) && candidates.has(exe);
    }) ?? null
  );
}
