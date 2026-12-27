import { afterEach, describe, expect, it, vi } from "vitest";
import { act, render, screen } from "@testing-library/react";
import { PHONE_QUERY, useIsPhone } from "./useIsPhone";

function Probe() {
  return <span data-testid="phone">{String(useIsPhone())}</span>;
}

afterEach(() => vi.unstubAllGlobals());

describe("useIsPhone", () => {
  it("matches a narrow window or a short touch screen", () => {
    expect(PHONE_QUERY).toBe("(max-width: 40rem), (max-height: 30rem) and (pointer: coarse)");
  });

  it("is false when matchMedia is missing", () => {
    vi.stubGlobal("matchMedia", undefined);
    render(<Probe />);
    expect(screen.getByTestId("phone").textContent).toBe("false");
  });

  it("follows the query", () => {
    let matches = true;
    let notify: () => void = () => undefined;
    vi.stubGlobal("matchMedia", (query: string) => ({
      get matches() {
        return query === PHONE_QUERY && matches;
      },
      addEventListener: (_type: string, listener: () => void) => {
        notify = listener;
      },
      removeEventListener: () => undefined,
    }));
    render(<Probe />);
    expect(screen.getByTestId("phone").textContent).toBe("true");
    matches = false;
    act(() => notify());
    expect(screen.getByTestId("phone").textContent).toBe("false");
  });
});
