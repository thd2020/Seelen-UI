import assert from "node:assert/strict";
import { test } from "node:test";
import { isShortcutPath, matchBlinkingTrayIcon, matchRestorableTrayIcon } from "./trayBlink.ts";

test("matchBlinkingTrayIcon matches by item path case-insensitively", () => {
  const icon = {
    sessionId: "wechat_1",
    isBlinking: true,
    executablePath: "c:\\program files\\tencent\\wechat\\wechat.exe",
  };
  const found = matchBlinkingTrayIcon(
    { path: " C:\\Program Files\\Tencent\\WeChat\\WeChat.exe ", relaunch: null },
    [],
    [icon],
  );
  assert.equal(found, icon);
});

test("matchBlinkingTrayIcon matches by relaunch command or open window process path", () => {
  const icon = {
    sessionId: "wecom_1",
    isBlinking: true,
    executablePath: "C:\\Apps\\WXWork\\WXWork.exe",
  };
  assert.equal(
    matchBlinkingTrayIcon(
      { path: "C:\\Users\\Alice\\Desktop\\WXWork.lnk", relaunch: null },
      [],
      [icon],
      "c:\\apps\\wxwork\\wxwork.exe",
    ),
    icon,
  );
  assert.equal(
    matchBlinkingTrayIcon(
      { path: "C:\\Apps\\Launcher.exe", relaunch: { command: "c:\\apps\\wxwork\\wxwork.exe" } as any },
      [],
      [icon],
    ),
    icon,
  );
  assert.equal(
    matchBlinkingTrayIcon(
      { path: "", relaunch: null },
      [{ process: { id: 10, path: "C:\\Apps\\WXWork\\WXWork.exe" } }],
      [icon],
    ),
    icon,
  );
});

test("isShortcutPath detects .lnk paths case-insensitively", () => {
  assert.equal(isShortcutPath("C:\\Users\\Alice\\Desktop\\WeChat.lnk"), true);
  assert.equal(isShortcutPath("  C:\\Users\\Alice\\Desktop\\WeChat.LNK  "), true);
  assert.equal(isShortcutPath("C:\\Apps\\WeChat.exe"), false);
  assert.equal(isShortcutPath(null), false);
});

test("matchBlinkingTrayIcon skips non-blinking icons and empty candidates", () => {
  const idle = {
    sessionId: "wechat_idle",
    isBlinking: false,
    executablePath: "C:\\Apps\\WeChat.exe",
  };
  const blinking = {
    sessionId: "wechat_blink",
    isBlinking: true,
    executablePath: "C:\\Apps\\WeChat.exe",
  };
  assert.equal(
    matchBlinkingTrayIcon({ path: "C:\\Apps\\WeChat.exe", relaunch: null }, [], [idle]),
    null,
  );
  assert.equal(
    matchBlinkingTrayIcon({ path: "C:\\Apps\\WeChat.exe", relaunch: null }, [], [idle, blinking]),
    blinking,
  );
  assert.equal(
    matchBlinkingTrayIcon(
      { path: "   ", relaunch: null },
      [],
      [{ sessionId: "blank", isBlinking: true, executablePath: "" }],
    ),
    null,
  );
});

function makeOperableIcon(
  overrides: Partial<{
    sessionId: string;
    executablePath: string;
    isVisible: boolean;
    isBlinking: boolean;
    windowHandle: string | null;
    uid: number | null;
    callbackMessage: number | null;
  }> = {},
) {
  return {
    sessionId: "icon_0",
    executablePath: "C:\\Program Files\\Tencent\\Weixin\\Weixin.exe",
    isVisible: true,
    isBlinking: false,
    windowHandle: "4587850_13000_1",
    uid: 0,
    callbackMessage: 33669,
    ...overrides,
  };
}

test("matchRestorableTrayIcon restores non-blinking desktop tray apps when no window is open", () => {
  const weixinIcon = makeOperableIcon({
    sessionId: "weixin_0",
    executablePath: "c:\\program files\\tencent\\weixin\\weixin.exe",
  });
  const wxworkIcon = makeOperableIcon({
    sessionId: "wxwork_0",
    executablePath: "C:\\Program Files (x86)\\WXWork\\WXWork.exe",
  });
  const qqIcon = makeOperableIcon({
    sessionId: "qq_3",
    executablePath: "C:\\Program Files\\Tencent\\QQNT\\QQ.exe",
    uid: 3,
  });

  assert.equal(
    matchRestorableTrayIcon(
      { path: "C:\\Program Files\\Tencent\\Weixin\\Weixin.exe", umid: null, relaunch: null },
      [],
      [weixinIcon, wxworkIcon, qqIcon],
    ),
    weixinIcon,
  );
  assert.equal(
    matchRestorableTrayIcon(
      { path: "C:\\Program Files (x86)\\WXWork\\WXWork.exe", umid: null, relaunch: null },
      [],
      [weixinIcon, wxworkIcon, qqIcon],
    ),
    wxworkIcon,
  );
  assert.equal(
    matchRestorableTrayIcon(
      { path: "C:\\Program Files\\Tencent\\QQNT\\QQ.exe", umid: "QQ", relaunch: null },
      [],
      [weixinIcon, wxworkIcon, qqIcon],
    ),
    qqIcon,
  );
  assert.equal(
    matchRestorableTrayIcon(
      { path: "C:\\Users\\Alice\\TaskBar\\WeChat.lnk", umid: null, relaunch: null },
      [],
      [weixinIcon],
      "C:\\Program Files\\Tencent\\Weixin\\Weixin.exe",
    ),
    weixinIcon,
  );
});

test("matchRestorableTrayIcon skips packaged MSIX apps, shell, browsers, hidden, and inoperable icons", () => {
  const claudeIcon = makeOperableIcon({
    sessionId: "claude_3",
    executablePath: "C:\\Program Files\\WindowsApps\\Claude_5.0_x64__abc\\app\\Claude.exe",
  });
  const explorerIcon = makeOperableIcon({
    sessionId: "explorer_501",
    executablePath: "C:\\Windows\\explorer.exe",
  });
  const chromeIcon = makeOperableIcon({
    sessionId: "chrome_1",
    executablePath: "C:\\Users\\Alice\\AppData\\Local\\Google\\Chrome\\Application\\chrome.exe",
  });
  const hiddenWeixin = makeOperableIcon({
    sessionId: "weixin_hidden",
    isVisible: false,
  });
  const inoperableWeixin = makeOperableIcon({
    sessionId: "weixin_no_cb",
    callbackMessage: null,
  });

  assert.equal(
    matchRestorableTrayIcon(
      {
        path: "C:\\Program Files\\WindowsApps\\Claude_5.0_x64__abc\\app\\Claude.exe",
        umid: "Claude_abc!Claude",
        relaunch: null,
      },
      [],
      [claudeIcon],
    ),
    null,
  );
  assert.equal(
    matchRestorableTrayIcon(
      { path: "C:\\Windows\\explorer.exe", umid: null, relaunch: null },
      [],
      [explorerIcon],
    ),
    null,
  );
  assert.equal(
    matchRestorableTrayIcon(
      {
        path: "C:\\Users\\Alice\\AppData\\Local\\Google\\Chrome\\Application\\chrome.exe",
        umid: "Chrome.ABC",
        relaunch: null,
      },
      [],
      [chromeIcon],
    ),
    null,
  );
  assert.equal(
    matchRestorableTrayIcon(
      { path: "C:\\Program Files\\Tencent\\Weixin\\Weixin.exe", umid: null, relaunch: null },
      [],
      [hiddenWeixin, inoperableWeixin],
    ),
    null,
  );
});

test("matchRestorableTrayIcon prefers blinking icons and ignores non-blinking icons when a window is open", () => {
  const idle = makeOperableIcon({ sessionId: "weixin_idle", isBlinking: false });
  const blinking = makeOperableIcon({ sessionId: "weixin_blink", isBlinking: true });
  const item = { path: "C:\\Program Files\\Tencent\\Weixin\\Weixin.exe", umid: null, relaunch: null };

  assert.equal(matchRestorableTrayIcon(item, [], [idle, blinking]), blinking);
  assert.equal(
    matchRestorableTrayIcon(
      item,
      [{ process: { id: 13000, path: "C:\\Program Files\\Tencent\\Weixin\\Weixin.exe" } }],
      [idle],
    ),
    null,
  );
});
