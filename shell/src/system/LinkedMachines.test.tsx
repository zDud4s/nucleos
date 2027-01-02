import { beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { QueryClientProvider } from "@tanstack/react-query";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/plugin-opener", () => ({ openUrl: vi.fn() }));
const daemon = vi.hoisted(() => ({ apiFetch: vi.fn(), apiText: vi.fn(), probeHealth: vi.fn() }));
vi.mock("../data/client", async (original) => ({
  ...(await original<typeof import("../data/client")>()),
  ...daemon,
}));

import { LinkedMachines } from "./LinkedMachines";
import { createAppQueryClient } from "../app/queryClient";
import { ApiRefusal } from "../data/client";
import type { CentralState } from "../data/central";
import type { RemoteDevice } from "../data/remote";
import { toastManager } from "../ui";

const ORIGIN = "https://studio-pc.example.ts.net";

/** What the daemon under the screen holds, and every change it was asked for. */
let state: CentralState;
let devices: RemoteDevice[];
let enabled: boolean;
let refusal: ApiRefusal | null;
let expiresIn: number;
let sent: [string, unknown][];

function machine(id: number, name: string, over: Partial<RemoteDevice> = {}): RemoteDevice {
  return {
    id,
    name,
    access_level: "read-only",
    created_at: "2026-10-29T09:00:00Z",
    last_seen_at: null,
    revoked_at: null,
    owner: false,
    kind: "node",
    ...over,
  };
}

function be(role: CentralState["role"], link: CentralState["link"] = null) {
  state = { role, protocol_version: 1, machine_id: "m1", link };
}

async function answer(path: string, init?: RequestInit): Promise<unknown> {
  const method = init?.method ?? "GET";
  if (method === "GET") {
    if (path === "/central/state") return state;
    if (path === "/remote/devices") return devices;
    if (path === "/central/projects") return { role: state.role, synced_at: null, projects: [] };
    if (path === "/remote/setup") {
      return {
        enabled,
        public_origin: enabled ? ORIGIN : "",
        serving: enabled,
        funnel: false,
        port_taken: false,
        tailscale: {
          installed: true,
          signed_in: true,
          dns_name: "studio-pc.example.ts.net",
          https_ok: true,
          consent_url: null,
          error: null,
        },
      };
    }
    throw new Error(`unexpected ${path}`);
  }
  const body: unknown = init?.body === undefined ? undefined : JSON.parse(String(init.body));
  sent.push([`${method} ${path}`, body]);
  if (refusal !== null) throw refusal;
  if (path === "/central/role") be("central");
  if (path === "/central/handoff/demote") be("unset");
  if (path === "/central/join") {
    if (method === "POST") be("node", { origin: ORIGIN, refused: false });
    else be("unset");
  }
  if (path === "/remote/devices/3") devices = devices.filter((device) => device.id !== 3);
  if (path === "/remote/pairing-codes") {
    return {
      code: "ABCDE-FGHJK",
      access_level: "read-only",
      device_name: (body as { device_name: string }).device_name,
      expires_at: new Date(Date.now() + expiresIn).toISOString(),
      owner: false,
    };
  }
  return undefined;
}

const toast = vi.spyOn(toastManager, "add");

beforeEach(() => {
  be("unset");
  devices = [];
  enabled = true;
  refusal = null;
  expiresIn = 300_000;
  sent = [];
  toast.mockClear();
  daemon.apiFetch.mockReset().mockImplementation(answer);
});

function renderScreen() {
  return render(
    <QueryClientProvider client={createAppQueryClient()}>
      <LinkedMachines />
    </QueryClientProvider>,
  );
}

const press = (name: string | RegExp) => fireEvent.click(screen.getByRole("button", { name }));
const type = (label: string, value: string) =>
  fireEvent.change(screen.getByLabelText(label), { target: { value } });

/** Past `ConfirmButton`'s dwell, so the second press is a decision and not a double-click. */
async function pastTheDwell(): Promise<void> {
  await act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 350));
  });
}

describe("LinkedMachines", () => {
  it("makes this machine the central, and stops", async () => {
    renderScreen();
    await screen.findByText("Use this machine as the central");
    press("Set as central");
    expect(await screen.findByText("No machine linked")).toBeDefined();
    press("Stop being the central");
    await pastTheDwell();
    press("Stop and unlink all");
    expect(await screen.findByText("Use this machine as the central")).toBeDefined();
    expect(sent).toEqual([
      ["PUT /central/role", { role: "central" }],
      ["POST /central/handoff/demote", undefined],
    ]);
  });

  it("joins with a code however it was typed, and leaves", async () => {
    renderScreen();
    await screen.findByText("Use this machine as the central");
    type("Or join a central at", ` ${ORIGIN} `);
    type("Pairing code", "abcde-fghjk ");
    press("Join");
    expect(await screen.findByText(ORIGIN)).toBeDefined();
    expect(screen.getByText("Not yet")).toBeDefined();
    expect(sent).toEqual([["POST /central/join", { origin: ORIGIN, code: "ABCDE-FGHJK" }]]);
    press("Leave");
    await pastTheDwell();
    press("Really leave");
    expect(await screen.findByText("Use this machine as the central")).toBeDefined();
  });

  it("says why a join was refused, every time, and keeps what was typed", async () => {
    refusal = new ApiRefusal(403, "pairing_refused", "");
    renderScreen();
    await screen.findByText("Use this machine as the central");
    type("Or join a central at", ORIGIN);
    type("Pairing code", "ABCDE-FGHJK");
    for (const times of [1, 2]) {
      await waitFor(() => expect(screen.getByRole("button", { name: "Join" })).toHaveProperty("disabled", false));
      press("Join");
      await waitFor(() => expect(toast).toHaveBeenCalledTimes(times));
    }
    expect(toast.mock.lastCall?.[0].title).toMatch(/code was not accepted/);
    expect(screen.getByLabelText("Pairing code")).toHaveProperty("value", "ABCDE-FGHJK");
  });

  it("lists linked machines only, and removes one", async () => {
    be("central");
    devices = [
      machine(4, "Phone", { kind: "browser" }),
      machine(3, "Laptop"),
      machine(2, "Old tower", { revoked_at: "2026-10-30T09:00:00Z" }),
    ];
    renderScreen();
    await screen.findByText("Laptop");
    expect(screen.queryByText("Phone")).toBeNull();
    expect(screen.queryByText("Old tower")).toBeNull();
    press("Remove Laptop");
    await pastTheDwell();
    press("Really remove Laptop");
    expect(await screen.findByText("No machine linked")).toBeDefined();
    expect(sent).toEqual([["DELETE /remote/devices/3", undefined]]);
  });

  it("asks for a machine's code, and drops it when that machine links", async () => {
    be("central");
    devices = [machine(3, "Laptop")];
    renderScreen();
    await screen.findByText(ORIGIN);
    await screen.findByText("Laptop");
    type("Machine name", "Tower");
    press("Create code");
    expect(await screen.findByLabelText("the pairing code for Tower")).toHaveProperty("value", "ABCDE-FGHJK");
    expect(sent).toEqual([
      ["POST /remote/pairing-codes", { device_name: "Tower", access_level: "read-only", kind: "node" }],
    ]);
    expect(toast).not.toHaveBeenCalled();
    devices = [machine(5, "Tower"), ...devices];
    await waitFor(() => expect(screen.queryByLabelText("the pairing code for Tower")).toBeNull(), {
      timeout: 8000,
    });
    expect(toast.mock.calls.map(([options]) => options.title)).toEqual(["Linked Tower"]);
  }, 15_000);

  it("offers a new code once one expires", async () => {
    be("central");
    expiresIn = -1000;
    renderScreen();
    await screen.findByText(ORIGIN);
    await screen.findByText("No machine linked");
    type("Machine name", "Tower");
    press("Create code");
    await screen.findByText("The code for Tower expired");
    expiresIn = 300_000;
    press("New code");
    expect(await screen.findByLabelText("the pairing code for Tower")).toBeDefined();
  });

  it("offers no code before remote access is on", async () => {
    be("central");
    enabled = false;
    renderScreen();
    await screen.findByText("No machine linked");
    await waitFor(() =>
      expect(daemon.apiFetch.mock.calls.some(([path]) => path === "/remote/setup")).toBe(true),
    );
    expect(screen.queryByRole("button", { name: "Create code" })).toBeNull();
  });

  it("says the central refused this machine, and can join again or forget it", async () => {
    be("node", { origin: ORIGIN, refused: true });
    renderScreen();
    expect(await screen.findByText("The central no longer accepts this machine")).toBeDefined();
    expect(screen.getByLabelText("Central address")).toHaveProperty("value", ORIGIN);
    press("Forget the central");
    expect(await screen.findByText("Use this machine as the central")).toBeDefined();
    expect(sent).toEqual([["DELETE /central/join", undefined]]);
  });

  it("offers nothing to change when the role cannot be read", async () => {
    daemon.apiFetch.mockRejectedValue(new ApiRefusal(403, "forbidden", ""));
    renderScreen();
    expect(await screen.findByText("This machine's role could not be read")).toBeDefined();
    expect(screen.queryByRole("button", { name: "Set as central" })).toBeNull();
  });
});
