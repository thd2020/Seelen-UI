<script lang="ts">
  import { invoke, SeelenCommand } from "@seelen-ui/lib";
  import { SystrayIconAction, type UserAppWindow, WegMiddleClickAction, WindowAttention } from "@seelen-ui/lib/types";
  import { FileIcon } from "libs/ui/svelte/components/Icon/index.ts";
  import { t } from "../../i18n/index.ts";
  import type { AppOrFileWegItem } from "../../types.ts";
  import { settingsState } from "../../state/settings.svelte.ts";
  import { focused, windowsState } from "../../state/windows.svelte.ts";
  import {
    beginAppContextMenuRequest,
    cancelAppContextMenuRequest,
    getUserApplicationContextMenu,
    isCurrentAppContextMenuRequest,
    launchItem,
    updateAppContextMenuJumpList,
  } from "../../appMenu.ts";
  import {
    dismissPreviewWidget,
    hoverPreviewDelay,
    onHoverPreviewItemLeave,
    triggerPreviewWidget,
  } from "../../previewWidget.ts";
  import { pickNextWindowToFocus, shouldCycleWindowsOnClick } from "../../windowCycle.ts";
  import { CssHandled } from "libs/ui/svelte/utils/animations.ts";
  import {
    findRestorableTrayIcon,
    getBadge,
    isTrayBlinkingForItem,
    markAppSeen,
    resolveShortcutTarget,
  } from "../../state/badge.svelte.ts";
  import { trayIcons } from "../../state/getters.svelte.ts";
  import { isShortcutPath } from "../../state/trayBlink.ts";
  import Icon from "libs/ui/svelte/components/Icon/Icon.svelte";
  import { onDestroy } from "svelte";

  interface Props {
    item: AppOrFileWegItem;
    windows: UserAppWindow[];
  }

  let { item, windows }: Props = $props();

  const settings = $derived(settingsState.value as any);

  const itemLabel = $derived(
    settings?.showWindowTitle && windows.length ? windows[0]!.title : null,
  );
  const isFocused = $derived(windows.some((w) => w.id === focused.value?.id));
  const blinkingTraySignature = $derived(
    trayIcons.value
      .filter((icon) => icon.isBlinking)
      .map((icon) => icon.sessionId)
      .join("|"),
  );
  const isTrayBlinking = $derived(isTrayBlinkingForItem(item, windows));
  const isFlashing = $derived(
    isTrayBlinking || windows.some((w) => w.attention === WindowAttention.Flashing),
  );
  const needsAttention = $derived(
    isFlashing || windows.some((w) => w.attention === WindowAttention.Highlighted),
  );
  const badge = $derived(getBadge(item, windows, needsAttention));

  // Opening the app shows the user what its notifications were about, so they no longer count
  // in the badge, while focused and from then on.
  $effect(() => {
    if (!isFocused) return;
    const focusedItem = item;
    markAppSeen(focusedItem, true);
    return () => markAppSeen(focusedItem, false);
  });

  $effect(() => {
    if (blinkingTraySignature && isShortcutPath(item.path)) {
      void resolveShortcutTarget(item.path, true);
    }
  });

  let itemEl: HTMLDivElement | null = $state(null);
  let hoverTimer: ReturnType<typeof setTimeout> | undefined;
  function cancelHover() {
    clearTimeout(hoverTimer);
  }
  function onPointerEnter(e: PointerEvent) {
    cancelHover();
    if (e.pointerType !== "mouse" || windows.length === 0 || e.buttons !== 0) return;
    hoverTimer = setTimeout(() => {
      if (itemEl && windows.length > 0) triggerPreviewWidget(itemEl, windows, true).catch(console.error);
    }, hoverPreviewDelay());
  }
  function onPointerLeave() {
    cancelHover();
    if (itemEl) onHoverPreviewItemLeave(itemEl);
  }
  onDestroy(() => {
    cancelHover();
    if (lastContextMenuSeq !== null) {
      cancelAppContextMenuRequest(lastContextMenuSeq);
    }
  });

  const RAPID_CYCLE_MS = 600;
  let lastCycled: { id: string; at: number } | null = null;

  async function onClick(e: MouseEvent) {
    cancelHover();
    if (windows.length > 1) {
      if (shouldCycleWindowsOnClick(e.ctrlKey, settings?.cycleWindowsTrigger)) {
        const now = performance.now();
        const rapidId = lastCycled && now - lastCycled.at < RAPID_CYCLE_MS ? lastCycled.id : null;
        const next = pickNextWindowToFocus(windows, windowsState.delayedFocused?.id, rapidId);
        if (next) {
          lastCycled = { id: next.id, at: now };
          dismissPreviewWidget();
          invoke(SeelenCommand.WegToggleWindowState, {
            id: next.id,
            wasFocused: false,
          });
        }
      } else {
        lastCycled = null;
        triggerPreviewWidget(itemEl!, windows);
      }
      return;
    }

    lastCycled = null;
    const win = windows[0];
    if (!win) {
      let resolvedTarget: string | null | undefined;
      if (trayIcons.value.length > 0 && isShortcutPath(item.path)) {
        resolvedTarget = await resolveShortcutTarget(item.path, true);
      }
      const candidateTray = findRestorableTrayIcon(item, windows, resolvedTarget);
      if (candidateTray) {
        // Re-query the backend so dead icons from exited/crashed apps are pruned first.
        const liveIcons = await invoke(SeelenCommand.GetSystemTrayIcons).catch(() => null);
        const liveTray = liveIcons ? findRestorableTrayIcon(item, windows, resolvedTarget, liveIcons) : candidateTray;
        if (liveTray) {
          try {
            await invoke(SeelenCommand.SendSystemTrayIconAction, {
              id: liveTray.sessionId,
              action: SystrayIconAction.LeftClick,
            });
            return;
          } catch (err) {
            console.error(err);
          }
        }
      }
      launchItem(item, false);
    } else {
      dismissPreviewWidget();
      invoke(SeelenCommand.WegToggleWindowState, {
        id: win.id,
        wasFocused: windowsState.delayedFocused?.id === win.id,
      });
    }
  }

  function onAuxClick(e: MouseEvent) {
    if (e.button !== 1) return;
    if (settings?.middleClickAction === WegMiddleClickAction.OpenNewInstance) {
      launchItem(item, false);
    } else {
      const win = windows[0];
      if (win) invoke(SeelenCommand.WegCloseApp, { id: win.id });
    }
  }

  const FAST_JUMP_LIST_MS = 120;
  let lastContextMenuSeq: number | null = null;

  async function onContextMenu(e: MouseEvent) {
    e.stopPropagation();
    dismissPreviewWidget();
    const seq = beginAppContextMenuRequest();
    lastContextMenuSeq = seq;
    const alignX = settingsState.popupAlignX;
    const alignY = settingsState.popupAlignY;
    const targetPath = item.relaunch?.command || item.path || null;

    const jumpListPromise = invoke(SeelenCommand.GetAppJumpList, {
      path: targetPath,
      umid: item.umid,
    }).catch(() => null);

    const quick = await Promise.race([
      jumpListPromise.then((jumpList) => ({ timedOut: false as const, jumpList })),
      new Promise<{ timedOut: true }>((resolve) => setTimeout(() => resolve({ timedOut: true }), FAST_JUMP_LIST_MS)),
    ]);

    if (!isCurrentAppContextMenuRequest(seq)) return;

    const menu = getUserApplicationContextMenu(
      $t,
      item,
      windows,
      quick.timedOut ? null : quick.jumpList,
      alignX,
      alignY,
    );
    invoke(SeelenCommand.TriggerContextMenu, {
      menu,
      forwardTo: null,
    }).catch(console.error);

    if (quick.timedOut) {
      jumpListPromise.then((jumpList) => {
        if (isCurrentAppContextMenuRequest(seq) && jumpList?.categories.length) {
          updateAppContextMenuJumpList(menu.identifier, jumpList);
        }
      });
    }
  }
</script>

<div
  bind:this={itemEl}
  role="menu"
  tabindex="0"
  class="weg-item-overlay"
  onpointerenter={onPointerEnter}
  onpointerleave={onPointerLeave}
  onpointerdown={cancelHover}
>
  <div
    role="menuitem"
    tabindex="0"
    class="weg-item"
    data-tooltip={windows.length ? undefined : item.displayName}
    data-tooltip-origin-y={settingsState.tooltipOrigin.y}
    data-tooltip-origin-x={settingsState.tooltipOrigin.x}
    data-tooltip-align-x={settingsState.popupAlignX}
    data-tooltip-align-y={settingsState.popupAlignY}
    onclick={onClick}
    onauxclick={onAuxClick}
    oncontextmenu={onContextMenu}
    onkeypress={() => {}}
  >
    <FileIcon class="weg-item-icon" path={item.relaunch?.icon || item.path} umid={item.umid} />
    {#if itemLabel}
      <div class="weg-item-title">{itemLabel}</div>
    {/if}

    {#if needsAttention}
      <div
        class="weg-item-attention-indicator"
        class:weg-item-attention-indicator-flashing={isFlashing}
      >
      </div>
    {/if}
  </div>

  {#if badge}
    <div class="weg-item-badge" class:weg-item-badge-is-dot={badge.type === "dot"} transition:CssHandled>
      {#if badge.type === "count"}
        {badge.count}
      {:else if badge.type === "color" || badge.type === "dot"}
        <div class="weg-item-badge-color" style:background-color={badge.color}></div>
      {:else if badge.type === "icon"}
        <Icon name={badge.name} />
      {:else if badge.type === "image"}
        <img src={badge.src} alt="" />
      {/if}
    </div>
  {/if}

  {#if settings?.showInstanceCounter && windows.length > 1}
    <div class="weg-item-instance-counter-badge" transition:CssHandled>
      {windows.length}
    </div>
  {/if}

  {#if !settings?.showWindowTitle}
    <div
      class="weg-item-open-sign"
      class:weg-item-open-sign-active={windows.length > 0}
      class:weg-item-open-sign-focused={isFocused}
      class:weg-item-open-sign-attention={needsAttention}
    >
    </div>
  {/if}
</div>

<style>
  .weg-item-badge-color {
    width: 100%;
    height: 100%;
  }
</style>
