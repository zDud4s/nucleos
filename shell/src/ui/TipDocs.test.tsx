import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen } from "@testing-library/react";

const invoke = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke }));

import { docsAvailable, resetDocsAvailable, startDocsProbe } from "../app/docs-link";
import { Tip } from "./Tip";
import { Term } from "./Term";

function bundled(body: string) {
  vi.stubGlobal(
    "fetch",
    vi.fn(() => Promise.resolve({ ok: true, text: () => Promise.resolve(body) } as Response)),
  );
}

async function probed() {
  startDocsProbe();
  await docsAvailable();
}

beforeEach(() => {
  resetDocsAvailable();
  invoke.mockReset();
  localStorage.setItem("nucleos.theme", "dark");
  document.documentElement.dataset.theme = "dark";
});
afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

describe("Tip with docs, probe already settled", () => {
  it("has the link in the very first render of the open popup", async () => {
    bundled('{"docs":1}');
    await probed();
    render(
      <Tip tip="why" docs="use/x/">
        word
      </Tip>,
    );
    fireEvent.focus(screen.getByText("word"));
    expect(screen.getByText("Learn more")).toBeTruthy();
  });

  it("has no link when the docs are not bundled", async () => {
    bundled("<!doctype html>");
    await probed();
    render(
      <Tip tip="why" docs="use/x/">
        word
      </Tip>,
    );
    fireEvent.focus(screen.getByText("word"));
    expect(screen.queryByText("Learn more")).toBeNull();
    expect(screen.getByRole("tooltip")).toBeTruthy();
  });
});

describe("Tip with docs, probe still unknown when the popup opens", () => {
  it("never adds the link to the open popup", async () => {
    let finish: (value: Response) => void = () => undefined;
    vi.stubGlobal(
      "fetch",
      vi.fn(() => new Promise<Response>((resolve) => (finish = resolve))),
    );
    startDocsProbe();
    render(
      <Tip tip="why" docs="use/x/">
        word
      </Tip>,
    );
    fireEvent.focus(screen.getByText("word"));
    await act(async () => {
      finish({ ok: true, text: () => Promise.resolve('{"docs":1}') } as Response);
      await docsAvailable();
    });
    expect(screen.queryByText("Learn more")).toBeNull();
    expect(screen.getByRole("tooltip")).toBeTruthy();
  });
});

describe("Tip carrying a link behaves as a hoverable popover", () => {
  async function setup() {
    bundled('{"docs":1}');
    await probed();
    render(
      <Tip tip="why" docs="use/x/">
        word
      </Tip>,
    );
    return screen.getByText("word");
  }

  it("is not a tooltip: dialog semantics, trigger has aria-expanded and aria-controls", async () => {
    const trigger = await setup();
    fireEvent.focus(trigger);
    expect(screen.queryByRole("tooltip")).toBeNull();
    const popup = screen.getByRole("dialog");
    expect(trigger.getAttribute("aria-expanded")).toBe("true");
    expect(trigger.getAttribute("aria-controls")).toBe(popup.id);
    expect(trigger.getAttribute("aria-describedby")).toBeNull();
  });

  it("reports aria-expanded false while closed", async () => {
    const trigger = await setup();
    expect(trigger.getAttribute("aria-expanded")).toBe("false");
  });

  it("keeps the focus open while the focus moves from the trigger onto the link", async () => {
    const trigger = await setup();
    fireEvent.focus(trigger);
    const link = screen.getByText("Learn more");
    fireEvent.blur(trigger, { relatedTarget: link });
    fireEvent.focus(link);
    expect(screen.getByText("Learn more")).toBe(link);
    expect(screen.getByRole("dialog").hasAttribute("hidden")).toBe(false);
  });

  it("closes when focus leaves the whole popover", async () => {
    const trigger = await setup();
    fireEvent.focus(trigger);
    fireEvent.blur(trigger, { relatedTarget: document.body });
    expect(screen.queryByText("Learn more")).toBeNull();
  });

  it("the link is a normal tab stop", async () => {
    const trigger = await setup();
    fireEvent.focus(trigger);
    const link = screen.getByText("Learn more");
    expect(link.getAttribute("tabindex")).toBeNull();
    expect(link.tagName).toBe("A");
  });

  it("Escape closes it and returns focus to the trigger", async () => {
    const trigger = await setup();
    fireEvent.focus(trigger);
    const link = screen.getByText("Learn more");
    link.focus();
    fireEvent.keyDown(link, { key: "Escape" });
    expect(screen.queryByText("Learn more")).toBeNull();
    expect(document.activeElement).toBe(trigger);
    // The restored focus must not reopen it.
    expect(trigger.getAttribute("aria-expanded")).toBe("false");
  });

  it("stays open while the pointer travels from the trigger to the popup", async () => {
    const trigger = await setup();
    vi.useFakeTimers();
    const root = trigger.parentElement as HTMLElement;
    fireEvent.mouseEnter(root);
    act(() => vi.advanceTimersByTime(800));
    expect(screen.getByText("Learn more")).toBeTruthy();
    fireEvent.mouseLeave(root);
    act(() => vi.advanceTimersByTime(50));
    expect(screen.getByText("Learn more")).toBeTruthy();
    fireEvent.mouseEnter(root);
    act(() => vi.advanceTimersByTime(1000));
    expect(screen.getByText("Learn more")).toBeTruthy();
  });

  it("closes a short delay after the pointer really leaves", async () => {
    const trigger = await setup();
    vi.useFakeTimers();
    const root = trigger.parentElement as HTMLElement;
    fireEvent.mouseEnter(root);
    act(() => vi.advanceTimersByTime(800));
    fireEvent.mouseLeave(root);
    act(() => vi.advanceTimersByTime(500));
    expect(screen.queryByText("Learn more")).toBeNull();
  });

  it("Term forwards the same behaviour", async () => {
    bundled('{"docs":1}');
    await probed();
    render(<Term term="gate" docs="use/x/" />);
    fireEvent.focus(screen.getByText("gate"));
    expect(screen.getByRole("dialog")).toBeTruthy();
  });
});

describe("Tip without a link keeps the tooltip behaviour", () => {
  it("is role=tooltip, described-by, closes at once on leave", async () => {
    bundled('{"docs":1}');
    await probed();
    render(<Tip tip="why">word</Tip>);
    const trigger = screen.getByText("word");
    expect(trigger.getAttribute("aria-describedby")).toBe(screen.getByRole("tooltip", { hidden: true }).id);
    vi.useFakeTimers();
    const root = trigger.parentElement as HTMLElement;
    fireEvent.mouseEnter(root);
    act(() => vi.advanceTimersByTime(800));
    expect(screen.getByText("why")).toBeTruthy();
    fireEvent.mouseLeave(root);
    expect(screen.queryByText("why")).toBeNull();
  });
});
