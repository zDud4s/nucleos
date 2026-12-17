import { describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen } from "@testing-library/react";
import { Tip } from "./Tip";

describe("Tip", () => {
  it("keeps the tip closed until it is asked for", () => {
    render(<Tip tip="the reason">the line</Tip>);
    expect(screen.queryByText("the reason")).toBeNull();
    expect(screen.getByText("the line")).toBeTruthy();
  });

  it("opens on hover after a delay and closes at once when the pointer leaves", () => {
    vi.useFakeTimers();
    try {
      const { container } = render(<Tip tip="the reason">the line</Tip>);
      const root = container.querySelector(".ui-tip") as HTMLElement;
      fireEvent.mouseEnter(root);
      expect(screen.queryByText("the reason")).toBeNull();
      act(() => {
        vi.advanceTimersByTime(700);
      });
      expect(screen.getByText("the reason")).toBeTruthy();
      fireEvent.mouseLeave(root);
      expect(screen.queryByText("the reason")).toBeNull();
    } finally {
      vi.useRealTimers();
    }
  });

  it("does not open when the pointer leaves before the delay", () => {
    vi.useFakeTimers();
    try {
      const { container } = render(<Tip tip="the reason">the line</Tip>);
      const root = container.querySelector(".ui-tip") as HTMLElement;
      fireEvent.mouseEnter(root);
      fireEvent.mouseLeave(root);
      act(() => {
        vi.advanceTimersByTime(1000);
      });
      expect(screen.queryByText("the reason")).toBeNull();
    } finally {
      vi.useRealTimers();
    }
  });

  it("opens on keyboard focus without moving it", () => {
    render(<Tip tip="the reason">the line</Tip>);
    const trigger = screen.getByText("the line");
    trigger.focus();
    fireEvent.focus(trigger);
    expect(screen.getByText("the reason")).toBeTruthy();
    expect(document.activeElement).toBe(trigger);
  });

  it("opens on a press, which is what touch sends, and pins it", () => {
    const { container } = render(<Tip tip="the reason">the line</Tip>);
    const root = container.querySelector(".ui-tip") as HTMLElement;
    fireEvent.click(screen.getByText("the line"));
    fireEvent.mouseLeave(root);
    expect(screen.getByText("the reason")).toBeTruthy();
    fireEvent.click(screen.getByText("the line"));
    expect(screen.queryByText("the reason")).toBeNull();
  });

  it("is a button for the keyboard: Enter and Space pin it, and aria-expanded follows", () => {
    render(<Tip tip="the reason">the line</Tip>);
    const trigger = screen.getByRole("button", { name: "the line" });
    expect(trigger.getAttribute("aria-expanded")).toBe("false");
    fireEvent.keyDown(trigger, { key: "Enter" });
    expect(trigger.getAttribute("aria-expanded")).toBe("true");
    expect(screen.getByText("the reason")).toBeTruthy();
    fireEvent.keyDown(trigger, { key: " " });
    expect(trigger.getAttribute("aria-expanded")).toBe("false");
    expect(screen.queryByText("the reason")).toBeNull();
  });

  it("closes on Escape and leaves focus where it was", () => {
    render(<Tip tip="the reason">the line</Tip>);
    const trigger = screen.getByText("the line");
    trigger.focus();
    fireEvent.focus(trigger);
    fireEvent.keyDown(trigger, { key: "Escape" });
    expect(screen.queryByText("the reason")).toBeNull();
    expect(document.activeElement).toBe(trigger);
  });

  it("closes on Escape even when only the pointer opened it", () => {
    const { container } = render(<Tip tip="the reason">the line</Tip>);
    vi.useFakeTimers();
    try {
      fireEvent.mouseEnter(container.querySelector(".ui-tip") as HTMLElement);
      act(() => {
        vi.advanceTimersByTime(700);
      });
      expect(screen.getByText("the reason")).toBeTruthy();
      fireEvent.keyDown(document, { key: "Escape" });
    } finally {
      vi.useRealTimers();
    }
    expect(screen.queryByText("the reason")).toBeNull();
  });

  it("closes a pinned tip on a press elsewhere", () => {
    render(<Tip tip="the reason">the line</Tip>);
    fireEvent.click(screen.getByText("the line"));
    expect(screen.getByText("the reason")).toBeTruthy();
    fireEvent.pointerDown(document.body);
    expect(screen.queryByText("the reason")).toBeNull();
  });

  it("opens on a touch tap and ignores the emulated mouse events that follow it", () => {
    const { container } = render(<Tip tip="the reason">the line</Tip>);
    const root = container.querySelector(".ui-tip") as HTMLElement;
    const trigger = screen.getByText("the line");
    fireEvent.pointerDown(trigger, { pointerType: "touch" });
    fireEvent.mouseEnter(root);
    fireEvent.focus(trigger);
    fireEvent.click(trigger);
    expect(screen.getByText("the reason")).toBeTruthy();
    fireEvent.mouseLeave(root);
    expect(screen.getByText("the reason")).toBeTruthy();
  });

  it("closes on a touch tap elsewhere, and a second tap on the trigger toggles it off", () => {
    render(<Tip tip="the reason">the line</Tip>);
    const trigger = screen.getByText("the line");
    fireEvent.pointerDown(trigger, { pointerType: "touch" });
    fireEvent.click(trigger);
    expect(screen.getByText("the reason")).toBeTruthy();
    fireEvent.pointerDown(document.body, { pointerType: "touch" });
    expect(screen.queryByText("the reason")).toBeNull();
    fireEvent.pointerDown(trigger, { pointerType: "touch" });
    fireEvent.click(trigger);
    expect(screen.getByText("the reason")).toBeTruthy();
    fireEvent.pointerDown(trigger, { pointerType: "touch" });
    fireEvent.click(trigger);
    expect(screen.queryByText("the reason")).toBeNull();
  });

  it("describes its trigger by the tip", () => {
    render(<Tip tip="the reason">the line</Tip>);
    const trigger = screen.getByText("the line");
    const id = trigger.getAttribute("aria-describedby");
    expect(id).toBeTruthy();
    fireEvent.focus(trigger);
    const tip = screen.getByRole("tooltip");
    expect(tip.id).toBe(id);
    expect(tip.textContent).toBe("the reason");
  });

  it("draws a named mark when it has a name and no children", () => {
    render(<Tip tip="the reason" name="About this" />);
    const mark = screen.getByRole("button", { name: "About this" });
    // The glyph is drawn in CSS (a mask), so the button has no text of its own.
    expect(mark.textContent).toBe("");
    expect(mark.getAttribute("aria-describedby")).toBeTruthy();
  });

  it("can keep the tip in the document for a description that is always read", () => {
    render(
      <Tip tip="the reason" persist>
        the line
      </Tip>,
    );
    expect(screen.getByText("the reason")).toBeTruthy();
    expect(screen.getByRole("tooltip", { hidden: true }).hasAttribute("hidden")).toBe(true);
  });

  it("hands a render-prop trigger the state it needs to wire its own control", () => {
    render(
      <Tip tip="the reason">
        {({ tipId, open, pinned, toggle }) => (
          <button type="button" aria-controls={tipId} aria-expanded={pinned} onClick={toggle}>
            {open ? "open" : "shut"}
          </button>
        )}
      </Tip>,
    );
    const button = screen.getByRole("button");
    expect(button.textContent).toBe("shut");
    fireEvent.click(button);
    expect(button.textContent).toBe("open");
    expect(button.getAttribute("aria-expanded")).toBe("true");
    expect(button.getAttribute("aria-controls")).toBe(screen.getByRole("tooltip").id);
  });
});
