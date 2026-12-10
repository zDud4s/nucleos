import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";

const invoke = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke }));

import { docsAvailable, resetDocsAvailable } from "../app/docs-link";
import { LearnMore } from "./LearnMore";
import { Tip } from "./Tip";
import { Term } from "./Term";
import { Disclosure } from "./Disclosure";

function bundled(body: string, ok = true) {
  vi.stubGlobal(
    "fetch",
    vi.fn(() => Promise.resolve({ ok, text: () => Promise.resolve(body) } as Response)),
  );
}

beforeEach(() => {
  resetDocsAvailable();
  invoke.mockReset();
  invoke.mockResolvedValue(undefined);
  localStorage.setItem("nucleos.theme", "dark");
  document.documentElement.dataset.theme = "dark";
});
afterEach(() => {
  vi.unstubAllGlobals();
  delete (globalThis as { isTauri?: boolean }).isTauri;
});

describe("LearnMore", () => {
  it("renders nothing while the check is pending", () => {
    vi.stubGlobal("fetch", vi.fn(() => new Promise(() => undefined)));
    render(<LearnMore page="use/x/" />);
    expect(screen.queryByText("Learn more")).toBeNull();
  });

  it.each([
    ["html", "<!doctype html>", true],
    ["404", "", false],
    ["docs 0", '{"docs":0}', true],
  ])("stays hidden when the marker is %s", async (_n, body, ok) => {
    bundled(body, ok);
    const fetchMock = globalThis.fetch as unknown as ReturnType<typeof vi.fn>;
    render(<LearnMore page="use/x/" />);
    await waitFor(() => expect(fetchMock).toHaveBeenCalled());
    await new Promise((r) => setTimeout(r, 0));
    expect(screen.queryByText("Learn more")).toBeNull();
  });

  it("stays hidden when the fetch throws", async () => {
    vi.stubGlobal("fetch", vi.fn(() => Promise.reject(new Error("x"))));
    render(<LearnMore page="use/x/" />);
    await new Promise((r) => setTimeout(r, 0));
    expect(screen.queryByText("Learn more")).toBeNull();
  });

  it("is a new-tab anchor in a browser, carrying the dark theme", async () => {
    bundled('{"docs":1}');
    render(<LearnMore page="use/x/" />);
    const link = (await screen.findByText("Learn more")) as HTMLAnchorElement;
    expect(link.tagName).toBe("A");
    expect(link.getAttribute("target")).toBe("_blank");
    expect(link.getAttribute("rel")).toContain("noopener");
    expect(link.getAttribute("href")).toBe("/docs/use/x/?theme=dark");
  });

  it("wears the same link classes as the desktop button", async () => {
    bundled('{"docs":1}');
    render(<LearnMore page="use/x/" />);
    const link = await screen.findByText("Learn more");
    expect(link.className).toBe("ui-button ui-button-link ui-learn-more");
  });

  it("carries the light theme when the shell is light", async () => {
    localStorage.setItem("nucleos.theme", "light");
    bundled('{"docs":1}');
    render(<LearnMore page="use/x/" />);
    const link = await screen.findByText("Learn more");
    expect(link.getAttribute("href")).toMatch(/\?theme=light$/);
  });

  it("under Tauri is a button that invokes open_docs and leaves the main window alone", async () => {
    (globalThis as { isTauri?: boolean }).isTauri = true;
    bundled('{"docs":1}');
    const open = vi.spyOn(window, "open").mockImplementation(() => null);
    render(<LearnMore page="use/x/" />);
    const button = await screen.findByText("Learn more");
    expect(button.tagName).toBe("BUTTON");
    fireEvent.click(button);
    expect(invoke).toHaveBeenCalledTimes(1);
    expect(invoke).toHaveBeenCalledWith("open_docs", { url: "/docs/use/x/?theme=dark" });
    expect(open).not.toHaveBeenCalled();
    open.mockRestore();
  });
});

describe("docs prop", () => {
  it("Tip shows the link only with docs", async () => {
    bundled('{"docs":1}');
    await docsAvailable();
    const { rerender } = render(
      <Tip tip="why" persist>
        word
      </Tip>,
    );
    expect(screen.queryByText("Learn more")).toBeNull();
    rerender(
      <Tip tip="why" persist docs="use/x/">
        word
      </Tip>,
    );
    expect(screen.getByText("Learn more")).toBeTruthy();
  });

  it("Term forwards docs", async () => {
    bundled('{"docs":1}');
    await docsAvailable();
    render(<Term term="gate" docs="use/x/" />);
    fireEvent.focus(screen.getByText("gate"));
    expect(screen.getByText("Learn more")).toBeTruthy();
  });

  it("Disclosure shows the link in its region only with docs", async () => {
    bundled('{"docs":1}');
    const { rerender } = render(
      <Disclosure label="More" defaultOpen>
        body
      </Disclosure>,
    );
    await new Promise((r) => setTimeout(r, 0));
    expect(screen.queryByText("Learn more")).toBeNull();
    rerender(
      <Disclosure label="More" defaultOpen docs="use/x/">
        body
      </Disclosure>,
    );
    expect(await screen.findByText("Learn more")).toBeTruthy();
  });
});
