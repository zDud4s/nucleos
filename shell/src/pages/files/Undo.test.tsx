import { act, cleanup, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { UNDO_NOTE_MS, UndoNote } from "./Undo";

afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

describe("UndoNote overlay", () => {
  it("leaves by itself after its window and keeps a polite status", () => {
    vi.useFakeTimers();
    const undo = { kind: "trash" as const, items: [{ id: "t", path: "a.txt", is_dir: false, size_bytes: 0, deleted_at: "" }] };
    render(<UndoNote undo={undo} busy={false} onUndo={() => {}} onDismiss={() => {}} />);
    expect(screen.getByRole("status").textContent).toBe("deleted a.txt");
    act(() => {
      vi.advanceTimersByTime(UNDO_NOTE_MS);
    });
    expect(screen.queryByRole("status")).toBeNull();
  });
});
