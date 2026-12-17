import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, screen, waitFor, within } from "@testing-library/react";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

const daemon = vi.hoisted(() => ({ apiFetch: vi.fn(), apiText: vi.fn(), probeHealth: vi.fn() }));
vi.mock("../data/client", async (original) => ({
  ...(await original<typeof import("../data/client")>()),
  ...daemon,
}));

import { invoke } from "@tauri-apps/api/core";
import { NAV_ITEMS } from "./nav";
import { daemonFetch, daemonState, renderApp } from "../test/harness";

beforeEach(() => {
  daemon.apiFetch.mockReset();
  daemon.apiText.mockReset();
  daemon.probeHealth.mockReset();

  daemon.probeHealth.mockResolvedValue(true);
  daemon.apiText.mockResolvedValue("daemon running");
  daemon.apiFetch.mockImplementation(daemonFetch(daemonState()));
  localStorage.clear();
});

/**
 * The whole app, every time, on purpose. The palette's own rules are unit-tested in
 * `ui/Palette.test.tsx`; what cannot be proven there is that the chord works on a page with no
 * palette of its own and reaches every destination the rail has, which needs the real shell, rail
 * and router.
 */
const PALETTE = { name: "Go to anything" };
const GO_TO = "Go to anything, Ctrl K";

function chord(modifier: "ctrlKey" | "metaKey") {
  fireEvent.keyDown(window, { key: "k", [modifier]: true });
}

/* ------------------------------------------------------------- A1, A2: the key -- */

describe("AppShell - the chord", () => {
  it("Ctrl+K opens the palette from Home", async () => {
    await renderApp({ initialPath: "/" });
    await screen.findByRole("navigation", { name: "Sections" });

    // Home has no palette of its own, so this proves the chord is global.
    expect(screen.queryByRole("dialog", PALETTE)).toBeNull();

    chord("ctrlKey");
    const palette = await screen.findByRole("dialog", PALETTE);
    expect(within(palette).getByRole("combobox")).toBeDefined();
  });

  it("Cmd+K opens it, and a second press puts it away", async () => {
    await renderApp({ initialPath: "/" });
    await screen.findByRole("navigation", { name: "Sections" });

    // The same fingers on a Mac keyboard.
    chord("metaKey");
    await screen.findByRole("dialog", PALETTE);

    chord("metaKey");
    await waitFor(() => {
      expect(screen.queryByRole("dialog", PALETTE)).toBeNull();
    });
  });
});

describe("AppShell - chat badge", () => {
  it("counts unread chats from every paired machine", async () => {
    localStorage.setItem(
      "nucleos-machines",
      JSON.stringify([{ id: "tower", name: "Tower", origin: "https://tower.example" }]),
    );
    const rest = daemonFetch(daemonState());
    daemon.apiFetch.mockImplementation(async (path: string, init?: RequestInit, machine?: string) => {
      if (path === "/assistant/chats") {
        return machine === "tower"
          ? [{ chat_id: "tower-chat", title: "Tower", waiting: 2, archived_at: null }]
          : [{ chat_id: "local-chat", title: "Local", waiting: 1, archived_at: null }];
      }
      return rest(path, init);
    });

    await renderApp({ initialPath: "/" });
    await screen.findByRole("link", { name: "Chats, 3 unread" });
  });
});

/* ------------------------------------------------------- A3, A4: the destinations -- */

describe("AppShell - every destination", () => {
  it("every destination in the rail is in the palette", async () => {
    await renderApp({ initialPath: "/" });
    await screen.findByRole("navigation", { name: "Sections" });

    chord("ctrlKey");
    const palette = await screen.findByRole("dialog", PALETTE);

    // Nineteen, read off the table the rail itself is built from, so a row
    // added to the nav cannot quietly fail to be reachable from here.
    expect(NAV_ITEMS.length).toBeGreaterThan(0);
    for (const item of NAV_ITEMS) {
      expect(within(palette).getByText(item.label)).toBeDefined();
    }
    expect(within(palette).getByText("Go to")).toBeDefined();
  });

  it("choosing Runs takes the router to /runs", async () => {
    const { router } = await renderApp({ initialPath: "/" });
    await screen.findByRole("navigation", { name: "Sections" });
    expect(router.state.location.pathname).toBe("/");

    chord("ctrlKey");
    const palette = await screen.findByRole("dialog", PALETTE);
    fireEvent.click(within(palette).getByText("Runs"));

    await waitFor(() => {
      expect(router.state.location.pathname).toBe("/runs");
    });
    // Closed and cleared on the way, so the palette is never left standing over
    // the page it just opened.
    await waitFor(() => {
      expect(screen.queryByRole("dialog", PALETTE)).toBeNull();
    });
  });
});

/* ---------------------------------------------------- A5, A6: the way out and in -- */

describe("AppShell - the rail has no palette control", () => {
  it("the rail carries no Go to control, and the chord still opens the palette", async () => {
    await renderApp({ initialPath: "/" });
    const nav = await screen.findByRole("navigation", { name: "Sections" });

    // The owner's call: the palette is reached by its chord only, not from a
    // row in the rail.
    expect(within(nav).queryByRole("button", { name: GO_TO })).toBeNull();
    expect(within(nav).queryByText("Go to…")).toBeNull();

    chord("ctrlKey");
    await screen.findByRole("dialog", PALETTE);
  });

  it("Escape closes it and gives the focus back", async () => {
    await renderApp({ initialPath: "/" });
    const nav = await screen.findByRole("navigation", { name: "Sections" });

    const origin = within(nav).getAllByRole("link")[0];
    origin.focus();
    chord("ctrlKey");
    await screen.findByRole("dialog", PALETTE);

    // On the document: Radix's dismissable layer listens on the ownerDocument,
    // and an event dispatched on `window` never reaches it.
    fireEvent.keyDown(document, { key: "Escape" });
    await waitFor(() => {
      expect(screen.queryByRole("dialog", PALETTE)).toBeNull();
    });

    // Restored on a frame rather than synchronously, which is why this is a
    // `waitFor` and not a bare assertion. A dialog that closes and leaves focus
    // on nothing strands anybody navigating by keyboard at the top of the page.
    await waitFor(() => {
      expect(document.activeElement).toBe(origin);
    });
  });
});

/* ------------------------------------------------------------- the quota notch -- */

describe("AppShell - the quota notch", () => {
  function withQuota() {
    const rest = daemonFetch(daemonState());
    daemon.apiFetch.mockImplementation(async (path: string, init?: RequestInit) =>
      path === "/quota"
        ? {
            providers: [
              {
                provider: "claude",
                fidelity: "official",
                read_at: "2026-09-19T05:00:00Z",
                windows: [
                  { window: "5h", used_fraction: 0.5, resets_at: null, stale: false, state: "ok" },
                ],
                detail: "",
                severity: "normal",
              },
            ],
            source: "sidecar",
            cached: false,
          }
        : rest(path, init),
    );
  }

  it("draws the notch inside the app when it is kept there", async () => {
    withQuota();
    vi.mocked(invoke).mockResolvedValue("contained");
    await renderApp({ initialPath: "/" });
    await screen.findByRole("button", { name: "Keep the notch in front of every window" });
  });

  /** Floating, the notch is the other window's to draw; drawn here too it would say it twice. */
  it("leaves it to the floating window when it floats", async () => {
    withQuota();
    vi.mocked(invoke).mockResolvedValue("global");
    await renderApp({ initialPath: "/" });
    await screen.findByRole("navigation", { name: "Sections" });
    await waitFor(() => expect(vi.mocked(invoke)).toHaveBeenCalledWith("notch_mode"));
    // Not even asked for: the contained notch is not mounted at all, rather than mounted and empty.
    await waitFor(() => expect(daemon.apiFetch).toHaveBeenCalled());
    expect(daemon.apiFetch).not.toHaveBeenCalledWith("/quota");
    expect(document.querySelector(".quota-notch")).toBeNull();
  });
});

/* ------------------------------------------------------ voice shortcuts, any tab -- */

describe("AppShell - the voice shortcuts", () => {
  const CHORDS = { hotkey: "Ctrl+Alt+D", memo_hotkey: "Ctrl+Alt+M", conversation_hotkey: "Ctrl+Alt+C", capture_hotkey: "Ctrl+Alt+N" };
  const registrations = () =>
    vi.mocked(invoke).mock.calls.filter(([command]) => command === "voice_register_hotkeys");

  function withVoiceConfig() {
    const rest = daemonFetch(daemonState());
    daemon.apiFetch.mockImplementation(async (path: string, init?: RequestInit) =>
      path.startsWith("/voice/config") ? CHORDS : rest(path, init),
    );
    // The `invoke` mock is module-wide and nothing resets it between tests: without this the second
    // test counts the first test's registration too.
    vi.mocked(invoke).mockReset();
    vi.mocked(invoke).mockImplementation(async (command: string) =>
      command === "voice_register_hotkeys" ? [] : command === "notch_mode" ? "global" : null,
    );
  }

  it("registers the chords with the Voz tab never mounted", async () => {
    withVoiceConfig();
    await renderApp({ initialPath: "/" });
    await screen.findByRole("navigation", { name: "Sections" });
    await waitFor(() => expect(registrations()).toHaveLength(1));
    expect(registrations()[0][1]).toEqual({
      dictation: "Ctrl+Alt+D", memo: "Ctrl+Alt+M", conversation: "Ctrl+Alt+C", capture: "Ctrl+Alt+N",
    });
  });

  it("does not register a second time when the Voz tab mounts", async () => {
    withVoiceConfig();
    await renderApp({ initialPath: "/voice" });
    await screen.findByRole("navigation", { name: "Sections" });
    await waitFor(() => expect(registrations()).toHaveLength(1));
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect(registrations()).toHaveLength(1);
  });
});

/* --------------------------------------------------------------- the phone shell -- */

describe("AppShell - the phone shell", () => {
  function phoneViewport(phone: boolean) {
    vi.stubGlobal("matchMedia", (query: string) => ({
      matches: phone && query.includes("40rem"),
      media: query,
      addEventListener: () => undefined,
      removeEventListener: () => undefined,
    }));
  }

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it("mounts the rail and no bars on a wide screen", async () => {
    phoneViewport(false);
    const { container } = await renderApp({ initialPath: "/" });
    await screen.findByRole("navigation", { name: "Sections" });
    expect(container.querySelector(".nav")).not.toBeNull();
    expect(container.querySelector(".topbar")).toBeNull();
    expect(container.querySelector(".tabbar")).toBeNull();
  });

  it("mounts the top bar and the tab bar, and no rail, on a phone", async () => {
    phoneViewport(true);
    const { container } = await renderApp({ initialPath: "/" });
    await waitFor(() => expect(container.querySelector(".tabbar")).not.toBeNull());
    expect(container.querySelector(".topbar")).not.toBeNull();
    expect(container.querySelector(".nav")).toBeNull();
    expect(container.querySelector(".app-main-notched")).toBeNull();
  });
});
