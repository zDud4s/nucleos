import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { useState } from "react";
import { Sheet } from "../ui/Sheet";
import { setWebHistory } from "./web-history";

function Opener({ onOpenChange }: { onOpenChange?: (open: boolean) => void }) {
  const [open, setOpen] = useState(false);
  return (
    <>
      <button type="button" onClick={() => setOpen(true)}>
        Mais
      </button>
      <Sheet
        open={open}
        title="Sheet"
        onOpenChange={(next) => {
          setOpen(next);
          onOpenChange?.(next);
        }}
      />
    </>
  );
}

function openSheet() {
  const trigger = screen.getByRole("button", { name: "Mais" });
  trigger.focus();
  fireEvent.click(trigger);
  return trigger;
}

beforeEach(() => {
  window.history.replaceState({ page: "under" }, "", "/");
  setWebHistory(true);
});
afterEach(() => {
  cleanup();
  setWebHistory(false);
});

describe("a sheet and Back", () => {
  it("closes on Back without leaving the page, and gives focus back", async () => {
    const onOpenChange = vi.fn();
    render(<Opener onOpenChange={onOpenChange} />);
    const trigger = openSheet();
    expect(window.history.state.nucleosSheet).toBeDefined();

    window.history.back();

    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(onOpenChange).toHaveBeenCalledWith(false);
    expect(window.history.state).toEqual({ page: "under" });
    await waitFor(() => expect(document.activeElement).toBe(trigger));
  });

  it("takes its entry back when closed from the screen", async () => {
    render(<Opener />);
    openSheet();

    fireEvent.keyDown(screen.getByRole("dialog"), { key: "Escape" });

    await waitFor(() => expect(window.history.state).toEqual({ page: "under" }));
  });

  it("leaves history alone when off", () => {
    setWebHistory(false);
    render(<Opener />);
    openSheet();
    expect(window.history.state).toEqual({ page: "under" });
  });
});
