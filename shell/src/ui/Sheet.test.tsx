import { describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";
import { OverlayProvider, useOverlayOpen } from "./overlay";
import { Sheet } from "./Sheet";

function Open() {
  return <span data-testid="overlay">{String(useOverlayOpen())}</span>;
}

describe("Sheet", () => {
  it("renders a named dialog with the ui-sheet class and a decorative handle", () => {
    render(
      <Sheet open onOpenChange={() => undefined} title="More">
        <p>Body</p>
      </Sheet>,
    );
    const dialog = screen.getByRole("dialog", { name: "More" });
    expect(dialog.className).toContain("ui-sheet");
    expect(dialog.querySelector(".ui-sheet-handle")?.getAttribute("aria-hidden")).toBe("true");
    expect(screen.getByText("Body")).toBeTruthy();
  });

  it("renders nothing while closed", () => {
    render(<Sheet open={false} onOpenChange={() => undefined} title="More" />);
    expect(screen.queryByRole("dialog")).toBeNull();
  });

  it("asks to close on Escape", () => {
    const onOpenChange = vi.fn();
    render(<Sheet open onOpenChange={onOpenChange} title="More" />);
    fireEvent.keyDown(screen.getByRole("dialog"), { key: "Escape" });
    expect(onOpenChange).toHaveBeenCalledWith(false);
  });

  it("registers as an overlay while open", () => {
    const { rerender } = render(
      <OverlayProvider>
        <Open />
        <Sheet open onOpenChange={() => undefined} title="More" />
      </OverlayProvider>,
    );
    expect(screen.getByTestId("overlay").textContent).toBe("true");
    rerender(
      <OverlayProvider>
        <Open />
        <Sheet open={false} onOpenChange={() => undefined} title="More" />
      </OverlayProvider>,
    );
    expect(screen.getByTestId("overlay").textContent).toBe("false");
  });
});
