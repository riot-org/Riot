/**
 * 原生菜单（macOS 应用菜单、Windows / Linux 托盘菜单）的文案和命令。
 *
 * 宿主按 `NATIVE_LABEL_KEYS` 里的键取文案（`src-tauri/src/app_menu.rs`、
 * `main_tray.rs`），菜单项被点时发回 `MenuCommand` 里的一个。
 */

import { type MessageKey, t } from "../i18n";

/** 转给界面执行的菜单命令。和全局快捷键一一对应（见 App.tsx）。 */
export type MenuCommand =
  | "newSession"
  | "openDir"
  | "openFile"
  | "quickOpen"
  | "closeTab"
  | "settings"
  | "checkUpdate"
  | "toggleSidebar"
  | "toggleTerminal"
  | "toggleBrowser"
  | "toggleFiles"
  | "toggleChanges"
  | "schedules"
  | "apps";

const NATIVE_LABEL_KEYS = [
  "about",
  "checkUpdate",
  "settings",
  "services",
  "hide",
  "hideOthers",
  "showAll",
  "quit",
  "file",
  "newSession",
  "openDir",
  "openFile",
  "quickOpen",
  "closeTab",
  "edit",
  "undo",
  "redo",
  "cut",
  "copy",
  "paste",
  "selectAll",
  "view",
  "toggleSidebar",
  "toggleTerminal",
  "toggleBrowser",
  "toggleFiles",
  "toggleChanges",
  "schedules",
  "apps",
  "fullscreen",
  "window",
  "minimize",
  "zoom",
  "help",
  "homepage",
  "releases",
  "issues",
  "trayShow",
  "trayQuit",
] as const;

/** 当前语言下的全部原生菜单文案，推给宿主用。 */
export function nativeMenuLabels(): Record<string, string> {
  return Object.fromEntries(
    NATIVE_LABEL_KEYS.map((k) => [k, t(`app.menu.${k}` satisfies MessageKey)]),
  );
}
