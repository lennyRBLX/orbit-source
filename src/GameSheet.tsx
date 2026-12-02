import { useLayoutEffect, useRef, type ReactNode } from "react";
import { Icon, Modal } from "./components";
import { t } from "./i18n";
import { PadSymbol } from "./PadSymbol";

export type SheetView =
  "downloads" | "platform" | "source" | "delivery" | "storage" | "about" | "everything";

export function GameSheet({
  view,
  title,
  back,
  close,
  children,
}: {
  view: SheetView;
  title: string;
  back: () => void;
  close: () => void;
  children: ReactNode;
}) {
  const previousView = useRef(view);
  useLayoutEffect(() => {
    document.documentElement.classList.add("game-sheet-open");
    return () => document.documentElement.classList.remove("game-sheet-open");
  }, []);
  useLayoutEffect(() => {
    const sheet = document.querySelector<HTMLElement>(".game-sheet");
    const previous = previousView.current;
    const returned =
      view === "downloads" &&
      ["platform", "source", "delivery", "storage"].includes(previous)
        ? sheet?.querySelector<HTMLElement>(
            `[data-setting="${previous}"]:not([disabled])`,
          )
        : null;
    const target =
      returned ||
      (view === "downloads"
        ? sheet?.querySelector<HTMLElement>(".sheet-primary:not(:disabled)")
        : null) ||
      sheet?.querySelector<HTMLElement>(
        "[data-initial-focus]:not([disabled])",
      ) ||
      sheet?.querySelector<HTMLElement>(".sheet-back");
    target?.focus({ preventScroll: true });
    previousView.current = view;
  }, [view]);
  return (
    <Modal
      title={title}
      close={close}
      className={`game-sheet game-sheet-${view}`}
      scrimClassName={`game-sheet-scrim game-sheet-scrim-${view}`}
    >
      <header className="sheet-heading">
        <button
          className="sheet-back sheet-visible-back"
          data-dialog-back
          onClick={back}
        >
          <Icon name="back" />
          {t("Back")}
        </button>
        <h2>{title}</h2>
      </header>
      {children}
      <div className="pad-hints game-pad-hints sheet-hints">
        <span>
          <PadSymbol name="cross" />
          {t("Select")}
        </span>
        <span>
          <PadSymbol name="circle" />
          {t("Back")}
        </span>
      </div>
    </Modal>
  );
}
