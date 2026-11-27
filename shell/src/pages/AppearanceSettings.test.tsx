import { afterEach, describe, expect, it } from "vitest";
import { fireEvent, render } from "@testing-library/react";
import { AppearanceSettings } from "./AppearanceSettings";

afterEach(() => {
  window.localStorage.removeItem("nucleos.theme");
  delete document.documentElement.dataset.theme;
});

describe("AppearanceSettings", () => {
  it("starts on System and stores and applies a click on Light", () => {
    const { getByRole } = render(<AppearanceSettings />);
    expect(getByRole("button", { name: "System" }).getAttribute("aria-pressed")).toBe("true");

    fireEvent.click(getByRole("button", { name: "Light" }));
    expect(getByRole("button", { name: "Light" }).getAttribute("aria-pressed")).toBe("true");
    expect(document.documentElement.dataset.theme).toBe("light");
    expect(window.localStorage.getItem("nucleos.theme")).toBe("light");
  });
});
