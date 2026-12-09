import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  docsAvailable,
  docsKnown,
  docsUrl,
  resetDocsAvailable,
  startDocsProbe,
} from "./docs-link";

function reply(body: string, ok = true) {
  return Promise.resolve({ ok, text: () => Promise.resolve(body) } as Response);
}

describe("docsUrl", () => {
  it("builds the page URL with the theme", () => {
    expect(docsUrl("use/remote-access/", "dark")).toBe("/docs/use/remote-access/?theme=dark");
    expect(docsUrl("", "light")).toBe("/docs/?theme=light");
  });

  it.each(["../x", "use/../x", "//evil", "https://x", "/abs", "a:b"])("rejects %s", (page) => {
    expect(docsUrl(page, "dark")).toBe("/docs/?theme=dark");
  });
});

describe("docsAvailable", () => {
  beforeEach(() => resetDocsAvailable());
  afterEach(() => vi.unstubAllGlobals());

  it("is true only for an OK response that parses to {docs:1}", async () => {
    vi.stubGlobal("fetch", vi.fn(() => reply('{"docs":1}')));
    expect(await docsAvailable()).toBe(true);
  });

  it.each([
    ["html", "<!doctype html>", true],
    ["404", "", false],
    ["zero", '{"docs":0}', true],
    ["null", "null", true],
  ])("is false for %s", async (_name, body, ok) => {
    vi.stubGlobal("fetch", vi.fn(() => reply(body, ok)));
    expect(await docsAvailable()).toBe(false);
  });

  it("is false when the fetch throws", async () => {
    vi.stubGlobal("fetch", vi.fn(() => Promise.reject(new Error("offline"))));
    expect(await docsAvailable()).toBe(false);
  });

  it("docsKnown is null until the probe settles, then the answer", async () => {
    vi.stubGlobal("fetch", vi.fn(() => reply('{"docs":1}')));
    expect(docsKnown()).toBeNull();
    startDocsProbe();
    expect(docsKnown()).toBeNull();
    await docsAvailable();
    expect(docsKnown()).toBe(true);
  });

  it("docsKnown is false after a failed probe", async () => {
    vi.stubGlobal("fetch", vi.fn(() => Promise.reject(new Error("offline"))));
    startDocsProbe();
    await docsAvailable();
    expect(docsKnown()).toBe(false);
  });

  it("startDocsProbe fetches once however often it is called", async () => {
    const fetchMock = vi.fn(() => reply('{"docs":1}'));
    vi.stubGlobal("fetch", fetchMock);
    startDocsProbe();
    startDocsProbe();
    await docsAvailable();
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it("fetches once per page load", async () => {
    const fetchMock = vi.fn(() => reply('{"docs":1}'));
    vi.stubGlobal("fetch", fetchMock);
    await docsAvailable();
    await docsAvailable();
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(fetchMock).toHaveBeenCalledWith("/docs/bundled.json");
  });
});
