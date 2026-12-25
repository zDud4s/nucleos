import { useState, type ReactNode } from "react";
import { Button } from "./Button";
import { Sheet } from "./Sheet";

export interface FilterSheetProps {
  /** The filter controls; mounted only while the sheet is open. */
  children: ReactNode;
  /** How many filters are on: shown on the trigger, and zero draws none. */
  active?: number;
  /** Drops every filter; the "Limpar" button appears only while some are on. */
  onClear?: () => void;
}

/**
 * The phone's "Filtro": one button that opens a page's filters in a bottom sheet, so a list does
 * not spend its first screen on controls. Runs, Feed and Mail share it.
 */
export function FilterSheet({ children, active = 0, onClear }: FilterSheetProps) {
  const [open, setOpen] = useState(false);
  return (
    <>
      <Button variant="quiet" aria-haspopup="dialog" onClick={() => setOpen(true)}>
        {active > 0 ? `Filtro (${active})` : "Filtro"}
      </Button>
      <Sheet open={open} onOpenChange={setOpen} title="Filtro">
        <div className="ui-filter-sheet">{children}</div>
        <div className="ui-filter-sheet-foot">
          {active > 0 && onClear !== undefined ? <Button onClick={onClear}>Limpar</Button> : null}
          <Button variant="primary" onClick={() => setOpen(false)}>
            Fechar
          </Button>
        </div>
      </Sheet>
    </>
  );
}
