import { afterEach, describe, expect, it } from "vitest";
import { act, render } from "@testing-library/react";
import { keyboardInset, useKeyboardInset } from "./useKeyboardInset";

function Probe() {
  useKeyboardInset();
  return null;
}

const original = Object.getOwnPropertyDescriptor(window, "visualViewport");

afterEach(() => {
  if (original) Object.defineProperty(window, "visualViewport", original);
  else Reflect.deleteProperty(window, "visualViewport");
  document.documentElement.style.removeProperty("--kb");
});

describe("useKeyboardInset", () => {
  it("computes the covered height and never goes negative", () => {
    expect(keyboardInset(800, { height: 500, offsetTop: 0 })).toBe(300);
    expect(keyboardInset(800, { height: 500, offsetTop: 100 })).toBe(200);
    expect(keyboardInset(800, { height: 900, offsetTop: 0 })).toBe(0);
  });

  it("writes --kb from the visual viewport and follows its resize", () => {
    const viewport = Object.assign(new EventTarget(), { height: window.innerHeight - 250, offsetTop: 0 });
    Object.defineProperty(window, "visualViewport", { configurable: true, value: viewport });
    render(<Probe />);
    expect(document.documentElement.style.getPropertyValue("--kb")).toBe("250px");
    viewport.height = window.innerHeight;
    act(() => {
      viewport.dispatchEvent(new Event("resize"));
    });
    expect(document.documentElement.style.getPropertyValue("--kb")).toBe("0px");
  });

  it("does nothing without a visual viewport", () => {
    Object.defineProperty(window, "visualViewport", { configurable: true, value: undefined });
    expect(() => render(<Probe />)).not.toThrow();
    expect(document.documentElement.style.getPropertyValue("--kb")).toBe("");
  });
});
