import { useEffect, useLayoutEffect, useRef, useState, type KeyboardEvent } from "react";
import { clampContextMenuPosition } from "./contextMenuModel";

export type ContextMenuEntry =
  | { kind: "separator"; id: string }
  | {
      kind?: "item";
      id: string;
      label: string;
      hint?: string;
      disabled?: boolean;
      primary?: boolean;
      danger?: boolean;
      onSelect: () => void;
    };

export interface ContextMenuProps {
  open: boolean;
  x: number;
  y: number;
  ariaLabel: string;
  items: ContextMenuEntry[];
  onClose: () => void;
}

const supportsNativePopover =
  typeof HTMLElement !== "undefined" &&
  typeof (HTMLElement.prototype as { showPopover?: unknown }).showPopover === "function";

export default function ContextMenu({
  open,
  x,
  y,
  ariaLabel,
  items,
  onClose,
}: ContextMenuProps) {
  const menuRef = useRef<HTMLDivElement | null>(null);
  const [pos, setPos] = useState<{ left: number; top: number }>({ left: x, top: y });

  // Popover lifecycle & initial focus only re-run when opening or repositioning to a new trigger point,
  // so unrelated item updates never tear down the popover or steal keyboard focus.
  useLayoutEffect(() => {
    const el = menuRef.current;
    if (!open || !el) return;

    if (supportsNativePopover) {
      try {
        if (!el.matches(":popover-open")) {
          (el as HTMLDivElement & { showPopover: () => void }).showPopover();
        }
      } catch {
        // Ignore if runtime blocks popover promotion; fixed fallback keeps it visible.
      }
    }

    const firstEnabled = el.querySelector<HTMLButtonElement>(
      'button[role="menuitem"]:not(:disabled)',
    );
    firstEnabled?.focus({ preventScroll: true });

    return () => {
      if (supportsNativePopover) {
        try {
          if (el.matches(":popover-open")) {
            (el as HTMLDivElement & { hidePopover: () => void }).hidePopover();
          }
        } catch {
          // ignore
        }
      }
    };
  }, [open, x, y]);

  useLayoutEffect(() => {
    const el = menuRef.current;
    if (!open || !el) return;
    const rect = el.getBoundingClientRect();
    const next = clampContextMenuPosition(
      x,
      y,
      rect.width || 196,
      rect.height || 160,
      window.innerWidth,
      window.innerHeight,
    );
    setPos((prev) => (prev.left === next.left && prev.top === next.top ? prev : next));
  }, [open, x, y, items]);

  useEffect(() => {
    if (!open) return;
    const onPointerDown = (e: PointerEvent) => {
      const el = menuRef.current;
      if (el && e.target instanceof Node && el.contains(e.target)) return;
      onClose();
    };
    const onDismiss = () => onClose();

    window.addEventListener("pointerdown", onPointerDown, true);
    window.addEventListener("scroll", onDismiss, true);
    window.addEventListener("resize", onDismiss);
    window.addEventListener("blur", onDismiss);
    return () => {
      window.removeEventListener("pointerdown", onPointerDown, true);
      window.removeEventListener("scroll", onDismiss, true);
      window.removeEventListener("resize", onDismiss);
      window.removeEventListener("blur", onDismiss);
    };
  }, [open, onClose]);

  if (!open) return null;

  function handleKeyDown(e: KeyboardEvent<HTMLDivElement>) {
    if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      onClose();
      return;
    }
    if (e.key === "Tab") {
      onClose();
      return;
    }
    const el = menuRef.current;
    if (!el) return;
    const buttons = Array.from(
      el.querySelectorAll<HTMLButtonElement>('button[role="menuitem"]:not(:disabled)'),
    );
    if (buttons.length === 0) return;
    const currentIndex = buttons.indexOf(document.activeElement as HTMLButtonElement);
    if (e.key === "ArrowDown") {
      e.preventDefault();
      const next = currentIndex < 0 ? 0 : (currentIndex + 1) % buttons.length;
      buttons[next]?.focus({ preventScroll: true });
    } else if (e.key === "ArrowUp") {
      e.preventDefault();
      const next = currentIndex < 0 ? buttons.length - 1 : (currentIndex - 1 + buttons.length) % buttons.length;
      buttons[next]?.focus({ preventScroll: true });
    } else if (e.key === "Home") {
      e.preventDefault();
      buttons[0]?.focus({ preventScroll: true });
    } else if (e.key === "End") {
      e.preventDefault();
      buttons[buttons.length - 1]?.focus({ preventScroll: true });
    }
  }

  return (
    <div
      ref={menuRef}
      {...(supportsNativePopover ? ({ popover: "manual" } as Record<string, string>) : {})}
      className="hm-context-menu"
      role="menu"
      aria-label={ariaLabel}
      style={{ left: pos.left, top: pos.top }}
      onPointerDown={(e) => e.stopPropagation()}
      onContextMenu={(e) => e.preventDefault()}
      onKeyDown={handleKeyDown}
    >
      {items.map((entry) => {
        if (entry.kind === "separator") {
          return <div key={entry.id} className="hm-menu-sep" role="separator" />;
        }
        const cls = [
          "hm-menu-item",
          entry.primary ? "is-primary" : "",
          entry.danger ? "is-danger" : "",
        ]
          .filter(Boolean)
          .join(" ");
        return (
          <button
            key={entry.id}
            type="button"
            role="menuitem"
            className={cls}
            disabled={entry.disabled}
            onClick={() => {
              onClose();
              entry.onSelect();
            }}
          >
            <span>{entry.label}</span>
            {entry.hint && <span className="hm-menu-hint">{entry.hint}</span>}
          </button>
        );
      })}
    </div>
  );
}
