import { useEffect, useRef } from "react";
const focusable =
  'button:not([disabled]), a[href], input:not([disabled]), select:not([disabled]), [tabindex="0"]';
export function useController(back: () => void, consoleBrowser = false) {
  const onBack = useRef(back);
  const onConsole = useRef(consoleBrowser);
  useEffect(() => {
    onBack.current = back;
    onConsole.current = consoleBrowser;
  }, [back, consoleBrowser]);
  useEffect(() => {
    let frame = 0,
      last = 0,
      held = "",
      enterHeld = false,
      dispatchingKey = false,
      clicking = false,
      cursorGuardUntil = 0,
      navigationOwned = false,
      cursorPress = false,
      cursorOnlyConfirm = false,
      nativeEchoUntil = 0,
      previousFrame = 0,
      stickScrollUntil = 0;
    let pointerPosition: { x: number; y: number } | null = null;
    function alertDialog() {
      return document.querySelector<HTMLElement>('[role="alertdialog"][aria-modal="true"]');
    }
    function sendKey(current: HTMLElement, key: string) {
      dispatchingKey = true;
      try {
        current.dispatchEvent(
          new KeyboardEvent("keydown", {
            key,
            bubbles: true,
            cancelable: true,
          }),
        );
      } finally {
        dispatchingKey = false;
      }
    }
    function browseSearchKey(key: string) {
      const current = document.activeElement as HTMLElement | null;
      if (
        current?.tagName !== "INPUT" ||
        current.getAttribute("aria-controls") !== "browse-results" ||
        current.closest("[inert]")
      )
        return false;
      const first = document
        .getElementById("browse-results")
        ?.querySelector<HTMLElement>(".game-tile");
      // Single-line Search has no vertical caret movement. Keep horizontal
      // arrows for editing, but provide an exit even when there are no results.
      const next =
        key === "ArrowUp"
          ? document.querySelector<HTMLElement>(
              '.main-nav [aria-current="page"]',
            )
          : key === "ArrowDown"
            ? first ||
              document.querySelector<HTMLElement>(
                '.browse .collection-tabs [aria-pressed="true"]',
              )
            : key === "Enter"
              ? first
              : null;
      if (!next) return false;
      next.focus();
      next.scrollIntoView({ block: "nearest", inline: "nearest" });
      return true;
    }
    function comboKey(key: string, onlyOpen = false) {
      const current = document.activeElement as HTMLElement | null;
      if (
        !current?.matches(
          onlyOpen
            ? '[role="combobox"][aria-expanded="true"]'
            : '[role="combobox"]',
        )
      )
        return false;
      sendKey(current, key);
      return true;
    }
    function goBack() {
      const alert = alertDialog();
      if (alert) {
        alert.querySelector<HTMLButtonElement>("[data-dialog-back]")?.click();
        return;
      }
      if (comboKey("Escape", true)) return;
      // A menu that owns its keys (Crossbar's choices) closes before the page.
      const current = document.activeElement as HTMLElement | null;
      if (current?.closest("[data-own-arrows]")) {
        const escape = new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true });
        dispatchingKey = true;
        try {
          current.dispatchEvent(escape);
        } finally {
          dispatchingKey = false;
        }
        if (escape.defaultPrevented) return;
      }
      const support = document.querySelector<HTMLElement>("[data-support-dialog]");
      const close = support ? support.querySelector<HTMLButtonElement>(".close") :
        document.querySelector<HTMLButtonElement>('[role="dialog"] [data-dialog-back]') ||
        document.querySelector<HTMLButtonElement>('[role="dialog"] .close');
      if (close) close.click();
      else if (document.dispatchEvent(new CustomEvent("orbit-page-back", { cancelable: true }))) onBack.current();
    }
    function railKey(key: string) {
      const current = document.activeElement as HTMLElement | null;
      const sideways = key === "ArrowLeft" || key === "ArrowRight";
      // Cinema's rows, strip and stage, and the popup menus, own the arrows
      // (an unhandled one falls through to the document's move).
      if (
        !(sideways && current?.closest("[data-virtual-rail]")) &&
        !(key.startsWith("Arrow") && current?.closest("[data-own-arrows]"))
      )
        return false;
      // The row can mount its next tile before moving controller focus to it.
      sendKey(current, key);
      return true;
    }
    function scrollDiscover(top: number) {
      if (!onConsole.current || !document.querySelector(".app.discover") ||
          alertDialog() ||
          document.querySelector('[role="dialog"]')) return false;
      // Vertical scrolling belongs to the page, not the horizontal row below
      // the PS5 browser cursor. Scrolling must not move the selected game.
      window.scrollBy({ top, left: 0, behavior: "auto" });
      return true;
    }
    function wheel(event: WheelEvent) {
      if (!onConsole.current || event.ctrlKey || event.defaultPrevented) return;
      if (performance.now() < stickScrollUntil) {
        event.preventDefault(); // Native wheel echo of the right stick.
        return;
      }
      if (!(event.target as HTMLElement)?.closest?.("[data-virtual-rail]") ||
          Math.abs(event.deltaY) <= Math.abs(event.deltaX)) return;
      const unit = event.deltaMode === 1 ? 16 : event.deltaMode === 2 ? window.innerHeight : 1;
      if (scrollDiscover(event.deltaY * unit)) event.preventDefault();
    }
    function scrollContent(direction: string) {
      if (direction !== "ArrowUp" && direction !== "ArrowDown") return false;
      const current = document.activeElement as HTMLElement | null;
      if (!current?.matches("[data-controller-scroll]")) return false;
      const region = current.closest<HTMLElement>("[data-scroll-region]");
      if (!region) return false;
      const down = direction === "ArrowDown";
      if (
        down
          ? region.scrollTop + region.clientHeight >= region.scrollHeight - 1
          : region.scrollTop <= 0
      )
        return false;
      region.scrollBy({ top: (down ? 1 : -1) * region.clientHeight * 0.7 });
      return true;
    }
    function move(direction: string) {
      const modal = alertDialog() || document.querySelector("[data-support-dialog]") || document.querySelector('[role="dialog"]');
      if (!modal && scrollContent(direction)) return;
      if (!modal && browseSearchKey(direction)) return;
      const scope = modal || document;
      const items = scope.querySelectorAll<HTMLElement>(focusable);
      const visible = (el: HTMLElement) => el.offsetWidth && el.offsetHeight && !el.closest("[inert]");
      const current = document.activeElement as HTMLElement | null;
      if (!current || current === scope || !scope.contains(current) || !current.matches(focusable) || !visible(current)) {
        for (const item of items) {
          if (visible(item)) { item.focus(); break; }
        }
        return;
      }
      const rect = current.getBoundingClientRect();
      const x = rect.x + rect.width / 2, y = rect.y + rect.height / 2;
      const horizontal = direction === "ArrowLeft" || direction === "ArrowRight";
      const sign = direction === "ArrowLeft" || direction === "ArrowUp" ? -1 : 1;
      let next: HTMLElement | undefined;
      let aligned = false;
      let best = Infinity;
      for (const item of items) {
        if (item === current || !visible(item)) continue;
        const r = item.getBoundingClientRect();
        const dx = r.x + r.width / 2 - x, dy = r.y + r.height / 2 - y;
        const primary = (horizontal ? dx : dy) * sign;
        if (primary <= 4) continue;
        // Overlap outranks distance. A strict improvement keeps DOM order on ties.
        const gap = horizontal
          ? Math.max(0, r.y - (rect.y + rect.height), rect.y - (r.y + r.height))
          : Math.max(0, r.x - (rect.x + rect.width), rect.x - (r.x + r.width));
        const score = primary + gap * 3 + Math.abs(horizontal ? dy : dx) * 0.01;
        if (aligned && gap > 0 || aligned === (gap === 0) && score >= best) continue;
        next = item;
        aligned = gap === 0;
        best = score;
      }
      next?.focus();
      next?.scrollIntoView({
        block: "nearest",
        inline: "nearest",
        behavior: "smooth",
      });
    }
    // Rings follow the controller or keyboard; pointer and touch input hide them.
    const root = document.documentElement;
    function pointer() {
      root.classList.add("pointer");
      cursorGuardUntil = 0;
      navigationOwned = cursorPress = cursorOnlyConfirm = false;
      nativeEchoUntil = 0;
    }
    function pointerMove(e: MouseEvent) {
      // A stationary browser cursor must not take ownership back from D-pad
      // navigation. Ignore movement echoes and small cursor jitter, but let
      // deliberate movement or touch switch back to pointer input.
      const position = { x: e.clientX, y: e.clientY };
      const pad = navigator.getGamepads?.()[0];
      if (
        pad &&
        (pad.buttons.slice(12, 16).some((button) => button.pressed) ||
          Math.abs(pad.axes[0] || 0) > 0.6 ||
          Math.abs(pad.axes[1] || 0) > 0.6)
      ) {
        pointerPosition = position;
        return;
      }
      const dx = pointerPosition ? position.x - pointerPosition.x : e.movementX || 0;
      const dy = pointerPosition ? position.y - pointerPosition.y : e.movementY || 0;
      const distance = dx * dx + dy * dy;
      // Some browsers report no movement delta for the first mouse event.
      const firstMouseMove = !pointerPosition && e.isTrusted &&
        (!("pointerType" in e) || e.pointerType === "mouse") &&
        (!onConsole.current || !navigationOwned);
      if (firstMouseMove || (distance > 0 && (!navigationOwned || distance >= 16))) {
        pointerPosition = position;
        pointer();
      } else if (!pointerPosition) pointerPosition = position;
    }
    function clickFocused() {
      clicking = true;
      try {
        (document.activeElement as HTMLElement | null)?.click();
      } finally {
        clicking = false;
      }
    }
    function confirm() {
      root.classList.remove("pointer");
      // Some console browsers also emit a native cursor click for X. It may
      // arrive after key/button release, so keep a short compatibility window.
      cursorGuardUntil = performance.now() + 600;
      if (!comboKey("Enter")) clickFocused();
    }
    function cursorConfirm(e: MouseEvent | PointerEvent) {
      if (clicking || e.button !== 0) return;
      // Internal .click() calls (for example closing a modal) have their own
      // target. They are not the console browser's native cursor activation.
      if (e.isTrusted === false && e.detail === 0) return;
      if (
        ("pointerType" in e && e.pointerType !== "mouse") ||
        (
          e as MouseEvent & {
            sourceCapabilities?: { firesTouchEvents: boolean };
          }
        ).sourceCapabilities?.firesTouchEvents
      ) {
        pointer();
        return;
      }
      const select = !!navigator.getGamepads?.()[0]?.buttons[0]?.pressed;
      const ownsConfirm =
        !root.classList.contains("pointer") &&
        ((onConsole.current && navigationOwned) ||
          select ||
          enterHeld ||
          held === "select" ||
          performance.now() < cursorGuardUntil);
      if (!ownsConfirm) {
        if (e.type === "pointerdown" || e.type === "mousedown") pointer();
        return;
      }
      // Capture before the browser moves focus to the tile under its cursor.
      // Read the pad here too: native mouse events can precede our RAF poll.
      e.preventDefault();
      e.stopImmediatePropagation();
      const now = performance.now();
      const down = e.type === "pointerdown" || e.type === "mousedown";
      if (down) {
        // A new native-only press must work immediately, including a second
        // X used to confirm an open dropdown. Do not treat it as an echo.
        if (cursorOnlyConfirm && !select && !enterHeld && held !== "select") {
          cursorGuardUntil = nativeEchoUntil = 0;
          cursorOnlyConfirm = false;
        }
        cursorPress = true;
      }
      if (select && held !== "select" && !enterHeld) {
        held = "select";
        if (now >= nativeEchoUntil) {
          cursorOnlyConfirm = false;
          confirm();
        }
      } else if (e.type === "click") {
        if (
          !select &&
          !enterHeld &&
          held !== "select" &&
          (now >= cursorGuardUntil || (cursorOnlyConfirm && !cursorPress))
        ) {
          // Some PS5 browsers expose X only as a cursor click. Navigation
          // owns the target until the user actually moves the pointer/touches.
          confirm();
          cursorOnlyConfirm = true;
          nativeEchoUntil = now + 200;
        }
        cursorPress = false;
      }
    }
    // Confirm may arrive through keyboard events, gamepad polling, or both.
    // Capture it before a widget handles it so one press stays one action even
    // when opening a page moves focus to a different button.
    function confirmKey(e: KeyboardEvent) {
      if (
        !dispatchingKey &&
        !e.isComposing &&
        !e.altKey &&
        !e.ctrlKey &&
        !e.metaKey &&
        !e.shiftKey &&
        [
          "ArrowUp",
          "ArrowDown",
          "ArrowLeft",
          "ArrowRight",
          "Home",
          "End",
          "Tab",
        ].includes(e.key)
      ) {
        navigationOwned = true;
        root.classList.remove("pointer");
        cursorGuardUntil = nativeEchoUntil = 0;
        cursorOnlyConfirm = false;
      }
      if (
        e.key !== "Enter" ||
        e.isComposing ||
        dispatchingKey ||
        e.altKey ||
        e.ctrlKey ||
        e.metaKey ||
        e.shiftKey
      )
        return;
      const repeated =
        enterHeld ||
        e.repeat ||
        held === "select" ||
        performance.now() < nativeEchoUntil;
      enterHeld = true;
      navigationOwned = true;
      root.classList.remove("pointer");
      if (repeated) {
        e.preventDefault();
        e.stopPropagation();
        return;
      }
      const target = document.activeElement as HTMLElement | null;
      if (
        target?.matches(
          'button:not([disabled]):not([role="combobox"]), a[href]',
        )
      ) {
        e.preventDefault();
        e.stopPropagation();
        confirm();
      }
    }
    function releaseKey(e: KeyboardEvent) {
      if (e.key === "Enter") {
        if (enterHeld) cursorGuardUntil = performance.now() + 600;
        enterHeld = false;
      }
    }
    function blur() {
      enterHeld = false;
      cursorGuardUntil = 0;
      navigationOwned = cursorPress = cursorOnlyConfirm = false;
      nativeEchoUntil = 0;
    }
    function key(e: KeyboardEvent) {
      if (e.defaultPrevented || e.isComposing) return;
      root.classList.remove("pointer");
      if (e.key === "Escape" || e.key === "BrowserBack") {
        // goBack's own Escape, unanswered: goBack goes on from there.
        if (dispatchingKey) return;
        e.preventDefault();
        goBack();
        return;
      }
      if ((e.target as HTMLElement).matches("input, select, textarea")) {
        if (
          !e.shiftKey &&
          !e.altKey &&
          !e.ctrlKey &&
          !e.metaKey &&
          browseSearchKey(e.key)
        )
          e.preventDefault();
        return;
      }
      if (e.key.startsWith("Arrow")) {
        e.preventDefault();
        move(e.key);
      }
    }
    document.addEventListener("keydown", confirmKey, true);
    document.addEventListener("keyup", releaseKey, true);
    document.addEventListener("keydown", key);
    const cursorEvents = [
      "pointerdown",
      "mousedown",
      "mouseup",
      "click",
    ] as const;
    for (const name of cursorEvents)
      document.addEventListener(name, cursorConfirm, true);
    document.addEventListener("pointermove", pointerMove, { passive: true });
    document.addEventListener("mousemove", pointerMove, { passive: true });
    document.addEventListener("touchstart", pointer, { passive: true });
    document.addEventListener("wheel", wheel, { passive: false });
    window.addEventListener("blur", blur);
    function shortcut(command: string) {
      if (
        alertDialog() ||
        document.querySelector(
          '[role="dialog"], [role="combobox"][aria-expanded="true"]',
        )
      )
        return;
      const gameCommand =
        command === "search"
          ? "favorite"
          : command === "details"
            ? "details"
            : null;
      if (gameCommand) {
        const action = document.querySelector<HTMLButtonElement>(
          `.native-game [data-command="${gameCommand}"]:not([disabled])`,
        );
        if (action) {
          action.click();
          return;
        }
      }
      if (command === "details") return;
      if (command === "search") {
        document
          .querySelector<HTMLButtonElement>(
            '.utilities [data-command="search"]',
          )
          ?.click();
        return;
      }
      // A page with collections (Cinema's Library and Downloads) steps
      // through them first, as on the PS5 app.
      const step = new CustomEvent("orbit-step", {
        detail: command === "nextTab" ? 1 : -1,
        cancelable: true,
      });
      if (!document.dispatchEvent(step)) return;
      const tabs = [
        ...document.querySelectorAll<HTMLButtonElement>(".main-nav button"),
      ];
      const current = tabs.findIndex(
        (button) => button.getAttribute("aria-current") === "page",
      );
      const next = current + (command === "nextTab" ? 1 : -1);
      if (current >= 0 && next >= 0 && next < tabs.length) {
        tabs[next].click();
        tabs[next].focus({ preventScroll: true });
      }
    }
    function tick(now: number) {
      const pad = navigator.getGamepads?.()[0];
      const elapsed = previousFrame ? Math.min(50, Math.max(0, now - previousFrame)) : 16;
      previousFrame = now;
      if (pad) {
        const vertical = pad.axes[3] || 0, horizontal = pad.axes[2] || 0;
        if (Math.abs(vertical) > 0.25 && Math.abs(vertical) >= Math.abs(horizontal) &&
            scrollDiscover(vertical * elapsed * 0.9)) stickScrollUntil = now + 100;
        const command = pad.buttons[0]?.pressed
          ? "select"
          : pad.buttons[1]?.pressed
            ? "back"
            : pad.buttons[2]?.pressed
              ? "details"
              : pad.buttons[3]?.pressed
                ? "search"
                : pad.buttons[4]?.pressed
                  ? "previousTab"
                  : pad.buttons[5]?.pressed
                    ? "nextTab"
                    : pad.buttons[12]?.pressed || pad.axes[1] < -0.6
                      ? "ArrowUp"
                      : pad.buttons[13]?.pressed || pad.axes[1] > 0.6
                        ? "ArrowDown"
                        : pad.buttons[14]?.pressed || pad.axes[0] < -0.6
                          ? "ArrowLeft"
                          : pad.buttons[15]?.pressed || pad.axes[0] > 0.6
                            ? "ArrowRight"
                            : "";
        if (
          command &&
          (command !== held ||
            (command.startsWith("Arrow") && now - last > 240))
        ) {
          root.classList.remove("pointer");
          navigationOwned = true;
          if (command === "select") {
            if (!enterHeld && now >= nativeEchoUntil) {
              cursorOnlyConfirm = false;
              confirm();
            }
          } else if (command === "back") goBack();
          else if (
            ["search", "details", "previousTab", "nextTab"].includes(command)
          )
            shortcut(command);
          else if (comboKey(command, true)) {
            // The dropdown owns its option navigation while it is open.
          } else if (railKey(command)) {
            // Virtual rows own horizontal navigation, including their edges.
          } else if (
            document.activeElement instanceof HTMLSelectElement &&
            (command === "ArrowUp" || command === "ArrowDown")
          ) {
            const select = document.activeElement;
            const direction = command === "ArrowUp" ? -1 : 1;
            let index = select.selectedIndex + direction;
            while (
              index >= 0 &&
              index < select.options.length &&
              select.options[index].disabled
            )
              index += direction;
            if (index >= 0 && index < select.options.length) {
              select.selectedIndex = index;
              select.dispatchEvent(new Event("change", { bubbles: true }));
            }
          } else move(command);
          last = now;
        }
        if (held === "select" && command !== "select") {
          cursorGuardUntil = now + 600;
          nativeEchoUntil = 0;
        }
        held = command;
      } else held = "";
      frame = requestAnimationFrame(tick);
    }
    frame = requestAnimationFrame(tick);
    return () => {
      document.removeEventListener("keydown", confirmKey, true);
      document.removeEventListener("keyup", releaseKey, true);
      document.removeEventListener("keydown", key);
      for (const name of cursorEvents)
        document.removeEventListener(name, cursorConfirm, true);
      document.removeEventListener("pointermove", pointerMove);
      document.removeEventListener("mousemove", pointerMove);
      document.removeEventListener("touchstart", pointer);
      document.removeEventListener("wheel", wheel);
      window.removeEventListener("blur", blur);
      cancelAnimationFrame(frame);
    };
  }, []);
}
