import type { ReactNode } from "react";
import { Dialog as DialogPrimitive } from "radix-ui";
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
  return (
    <DialogPrimitive.Root open={open} onOpenChange={onOpenChange}>
      <DialogPrimitive.Portal>
        <DialogPrimitive.Overlay className="ui-sheet-scrim" />
        <DialogPrimitive.Content className="ui-sheet" aria-describedby={undefined}>
          <OverlayReporter />
          <div className="ui-sheet-handle" aria-hidden="true" />
          <DialogPrimitive.Title className="ui-sheet-title">{title}</DialogPrimitive.Title>
          <div className="ui-sheet-body">{children}</div>
        </DialogPrimitive.Content>
      </DialogPrimitive.Portal>
    </DialogPrimitive.Root>
  );
}
