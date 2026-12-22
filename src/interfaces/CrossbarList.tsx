// Crossbar's list: the focused row stays put under the category bar and the
// list moves around it, as on the PS5 (the same on the PS5 app and Orbit
// Zero). Rows above the focused one fade; the page itself never scrolls.
import { useEffect, useLayoutEffect, useRef, type KeyboardEvent, type ReactNode, type WheelEvent } from "react";

import { useRetainedSelection } from "../QueuePosition";

export interface XbRow {
  key: string;
  // A small label that heads a run of rows ("NEW ON ORBIT"); not focusable.
  label?: string;
  // The row's content, inside its focus target; focused rows show more.
  render: (focused: boolean) => ReactNode;
  // Buttons beside the content, shown while the row is focused.
  actions?: ReactNode | (() => ReactNode);
  // Cross on the row itself (rows can also hold their own buttons).
  activate?: () => void;
  activateOnClick?: boolean;
  disabled?: boolean;
  // A setting-like row: focused, it stays one line instead of growing into a card.
  compact?: boolean;
}

// The focused row's top, in rem below the top of the track.
const kSlot = 6;
// The focus slot is near the top. Leave extra rows above for animated
// travel, and enough below for tall displays and fast wheel input.
const windowRows = 40;
const before = 10;

export function CrossbarList({
  rows,
  current,
  setCurrent,
  back,
  ariaLabel,
}: {
  rows: XbRow[];
  current: string | undefined;
  setCurrent: (key: string) => void;
  // Circle inside a folder: leave it (return false to let the app go back).
  back?: () => boolean;
  ariaLabel: string;
}) {
  const rail = useRef<HTMLDivElement>(null);
  const realign = useRef<(() => void) | undefined>(undefined);
  const requested = useRef<string | undefined>(undefined);
  const outgoing = useRef<string | undefined>(undefined);
  const anchor = useRef<{ node: HTMLElement; top: number; start: number; offset: number } | null>(null);
  const keys: string[] = [];
  const indices: number[] = [];
  for (let i = 0; i < rows.length; i++) {
    if (rows[i].label) continue;
    keys.push(rows[i].key);
    indices.push(i);
  }
  const focusedKey = useRetainedSelection(keys, current);
  const at = Math.max(0, keys.indexOf(focusedKey ?? ""));
  const start = Math.max(0, Math.min(at - before, keys.length - windowRows));
  const end = Math.min(keys.length, start + windowRows);
  // Keep labels with their following item. The outgoing focus normally
  // stays in overscan, except for jumps to a distant job or folder.
  const first = start ? indices[start - 1] + 1 : 0;
  const last = end === keys.length ? rows.length : indices[end - 1] + 1;
  const mounted = first || last < rows.length ? rows.slice(first, last) : rows;
  const old = outgoing.current && outgoing.current !== focusedKey ? keys.indexOf(outgoing.current) : -1;
  const leaving = old >= 0 && (old < start || old >= end);
  useLayoutEffect(() => {
    const list = rail.current;
    const row = list?.querySelector<HTMLElement>(".xb-row.on");
    if (!list || !row) return;
    const align = () => {
      if (!list.offsetWidth) return;
      const rem = parseFloat(getComputedStyle(document.documentElement).fontSize) || 16;
      const previous = anchor.current;
      let offset = previous?.offset ?? 0;
      if (previous && previous.start !== start) {
        // The same unfocused row in both windows gives the exact height
        // removed, including gaps and labels. Offset the layout immediately
        // so only the actual step is animated by the rail's transform.
        offset = list.contains(previous.node) ? offset + previous.top - previous.node.offsetTop : 0;
      }
      const reference = (row.previousElementSibling || row) as HTMLElement;
      anchor.current = { node: reference, top: reference.offsetTop, start, offset };
      const shift = row.offsetTop - kSlot * rem + offset;
      list.style.marginTop = `${offset}px`;
      list.style.transform = `translateY(${-shift}px)`;
    };
    align();
    const active = document.activeElement;
    const inside = list.contains(active);
    if ((requested.current || (inside && !row.contains(active)) || active === document.body) &&
        !document.querySelector('dialog[open], [role="dialog"]')) {
      row.querySelector<HTMLElement>(".xb-row-main")?.focus({ preventScroll: true });
    }
    requested.current = undefined;
    realign.current = align;
    return () => { realign.current = undefined; };
  }, [focusedKey, start, at, rows.length]);
  // The hidden panel can be resized while details are on top. Re-measure
  // the live selection on return even when its key did not change.
  useLayoutEffect(() => {
    const list = rail.current;
    if (!list) return;
    const resize = () => realign.current?.();
    let hidden = false;
    const observer = typeof ResizeObserver === "undefined" ? undefined : new ResizeObserver(([entry]) => {
      const visible = entry.contentRect.width > 0;
      if (visible && hidden) resize();
      hidden = !visible;
    });
    observer?.observe(list);
    window.addEventListener("resize", resize);
    return () => {
      observer?.disconnect();
      window.removeEventListener("resize", resize);
    };
  }, []);
  // A row that disappears (a finished download) hands the focus to its neighbour.
  useEffect(() => {
    if (focusedKey && focusedKey !== current) setCurrent(focusedKey);
  }, [focusedKey, current, setCurrent]);
  const move = (delta: number) => {
    const next = keys[at + delta];
    if (!next) return false;
    requested.current = next;
    setCurrent(next);
    return true;
  };
  function key(e: KeyboardEvent<HTMLDivElement>) {
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      // Up and down always step a whole row, from its buttons too.
      if (move(e.key === "ArrowDown" ? 1 : -1) || e.key === "ArrowDown") e.preventDefault();
    } else if ((e.key === "Escape" || e.key === "BrowserBack") && back?.()) {
      e.preventDefault();
    }
  }
  function wheel(e: WheelEvent<HTMLDivElement>) {
    if (Math.abs(e.deltaY) < 8) return;
    move(e.deltaY > 0 ? 1 : -1);
  }
  let focusableIndex = start;
  return (
    <div className="xb-track" onKeyDown={key} onWheel={wheel}>
      <div className="xb-rail" ref={rail} role="list" aria-label={ariaLabel} style={{ position: "relative" }}>
        {(leaving ? [...mounted, rows[indices[old]]] : mounted).map((row) => {
          if (row.label)
            return (
              <p className="xb-label-row" key={row.key} role="presentation">
                {row.label}
              </p>
            );
          const departing = leaving && row.key === outgoing.current;
          const index = departing ? old : focusableIndex++;
          const focused = row.key === focusedKey;
          return (
            <div
              key={row.key}
              role="listitem"
              aria-posinset={index + 1}
              aria-setsize={keys.length}
              style={departing ? { position: "absolute", top: "-100vh" } : undefined}
              data-xb-row={row.key}
              className={`xb-row${focused ? " on" : ""}${index < at ? " above" : ""}${row.disabled ? " off" : ""}${row.compact ? " compact" : ""}`}
              onFocus={() => {
                outgoing.current = row.key;
                if (row.key !== current) setCurrent(row.key);
              }}
            >
              <button
                className="xb-row-main"
                aria-current={focused || undefined}
                tabIndex={departing ? -1 : undefined}
                onMouseDown={(e) => { if (row.activateOnClick) e.preventDefault(); }}
                onClick={() => ((focused || row.activateOnClick) && row.activate ? row.activate() : setCurrent(row.key))}
              >
                {row.render(focused)}
              </button>
              {focused && row.actions && <div className="xb-row-actions">{typeof row.actions === "function" ? row.actions() : row.actions}</div>}
            </div>
          );
        })}
      </div>
    </div>
  );
}
