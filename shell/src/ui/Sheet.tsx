import { useRef, type ReactNode } from "react";
import { Dialog as DialogPrimitive } from "radix-ui";
import { useBackToClose } from "../lib/web-history";
import { OverlayReporter } from "./overlay";

export interface SheetProps {
  /** Controlled, like `Modal`. */
  open: boolean;
  /** Called with `false` on Escape, a tap on the scrim, and the close button. */
  onOpenChange: (open: boolean) => void;
  /** The sheet's accessible name; drawn as the heading. */
  title: string;
  children?: ReactNode;
}

/**
 * A bottom sheet for the phone: Radix's dialog (focus trap, Escape, inert page) like `Modal`,
 * reported to the overlay registry so native webviews step aside. The handle is decoration only;
 * there are no gestures. Styled by `.ui-sheet` in the phone stylesheet.
 */
export function Sheet({ open, onOpenChange, title, children }: SheetProps) {
  // Radix returns focus to its own `Trigger`, and these sheets are opened by plain buttons.
  const opener = useRef<HTMLElement | null>(null);
  useBackToClose(open, () => onOpenChange(false));

  return (
    <DialogPrimitive.Root open={open} onOpenChange={onOpenChange}>
      <DialogPrimitive.Portal>
        <DialogPrimitive.Overlay className="ui-sheet-scrim" />
        <DialogPrimitive.Content
          className="ui-sheet"
          aria-describedby={undefined}
          onOpenAutoFocus={() => {
            // Runs before the focus moves into the sheet.
            opener.current = document.activeElement instanceof HTMLElement ? document.activeElement : null;
          }}
          onCloseAutoFocus={(event) => {
            if (opener.current === null || !opener.current.isConnected) return;
            event.preventDefault();
            opener.current.focus();
          }}
        >
          <OverlayReporter />
          <div className="ui-sheet-handle" aria-hidden="true" />
          <DialogPrimitive.Title className="ui-sheet-title">{title}</DialogPrimitive.Title>
          <div className="ui-sheet-body">{children}</div>
        </DialogPrimitive.Content>
      </DialogPrimitive.Portal>
    </DialogPrimitive.Root>
  );
}
