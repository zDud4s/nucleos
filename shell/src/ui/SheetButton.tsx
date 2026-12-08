import { useState, type ReactNode } from "react";
import { Button } from "./Button";
import { Drawer } from "./Drawer";

export interface SheetButtonProps {
  /** The trigger's text. */
  label: ReactNode;
  /** The sheet's heading and accessible name. */
  title: string;
  /** Shown as the trigger's tooltip. */
  hint?: string;
  children: ReactNode;
}

/**
 * A quiet button that opens secondary content in a side sheet instead of unfolding it into the
 * page. The content is mounted only while the sheet is open, so a closed one costs no fetch.
 */
export function SheetButton({ label, title, hint, children }: SheetButtonProps) {
  const [open, setOpen] = useState(false);
  return (
    <>
      <Button variant="quiet" aria-haspopup="dialog" title={hint} onClick={() => setOpen(true)}>
        {label}
      </Button>
      {open ? (
        <Drawer title={title} onClose={() => setOpen(false)}>
          {children}
        </Drawer>
      ) : null}
    </>
  );
}
