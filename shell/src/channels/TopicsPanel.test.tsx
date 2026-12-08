import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, screen, waitFor, within } from "@testing-library/react";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
const daemon = vi.hoisted(() => ({ apiFetch: vi.fn() }));
vi.mock("../data/client", async (original) => ({
  ...(await original<typeof import("../data/client")>()),
  apiFetch: daemon.apiFetch,
}));

import type { Channel, ChannelTopics } from "../data/channels";
import { renderWithQuery } from "../test/harness";
import { TopicsPanel } from "./TopicsPanel";

const channel = { id: "telegram", settings_area: "channels/telegram" } as Channel;
const readout: ChannelTopics = {
  supported: true,
  topics_auto: true,
  topics: [
    { category: "trabalho", state: "active", reason: null },
    { category: "verificacao", state: "creating", reason: null },
    { category: "limpeza", state: "stale", reason: null },
    { category: "falhas", state: "unavailable", reason: "no_rights" },
    { category: "outros", state: null, reason: null },
  ],
};

function answer(topics: ChannelTopics) {
  daemon.apiFetch.mockImplementation(async (path: string, init?: { method?: string }) => {
    if (path.endsWith("/topics")) return topics;
    if (path.startsWith("/settings/")) {
      return init?.method === "PUT"
        ? { version: 4 }
        : { body: { stream_edits: false }, version: 3, schema: { type: "object" } };
    }
    return undefined;
  });
}

beforeEach(() => {
  daemon.apiFetch.mockReset();
  answer(readout);
});

const row = (name: string) => screen.getByRole("listitem", { name });

describe("TopicsPanel", () => {
  it("draws one row per category with its state and keeps the reason in a tip", async () => {
    renderWithQuery(<TopicsPanel channel={channel} />);
    await screen.findByRole("switch", { name: "Auto topics" });
    expect(within(row("Trabalho")).getByText("Active")).toBeTruthy();
    expect(within(row("Verificação")).getByText("Creating")).toBeTruthy();
    expect(within(row("Limpeza")).getByText("Stale")).toBeTruthy();
    expect(within(row("Falhas")).getByText("Unavailable")).toBeTruthy();
    expect(within(row("Outros")).getByText("Not created")).toBeTruthy();
    expect(within(row("Falhas")).getByRole("button", { name: "About Falhas" })).toBeTruthy();
    expect(within(row("Trabalho")).queryByRole("button", { name: "About Trabalho" })).toBeNull();
  });

  it("recreates the topic of the row", async () => {
    renderWithQuery(<TopicsPanel channel={channel} />);
    await screen.findByRole("switch", { name: "Auto topics" });
    fireEvent.click(within(row("Falhas")).getByRole("button", { name: "Recreate" }));
    await waitFor(() =>
      expect(daemon.apiFetch).toHaveBeenCalledWith("/channels/telegram/topics/falhas/recreate", { method: "POST" }),
    );
  });

  it("writes topics_auto into the channel's settings without dropping the rest", async () => {
    renderWithQuery(<TopicsPanel channel={channel} />);
    const auto = (await screen.findByRole("switch", { name: "Auto topics" })) as HTMLInputElement;
    await waitFor(() => expect(auto.disabled).toBe(false));
    fireEvent.click(auto);
    await waitFor(() =>
      expect(daemon.apiFetch).toHaveBeenCalledWith("/settings/machine/channels%2Ftelegram", {
        method: "PUT",
        body: JSON.stringify({ body: { stream_edits: false, topics_auto: false }, version: 3 }),
      }),
    );
  });

  it("draws nothing for a channel without topics", async () => {
    answer({ supported: false, topics_auto: true, topics: [] });
    const { container } = renderWithQuery(<TopicsPanel channel={channel} />);
    await waitFor(() => expect(daemon.apiFetch).toHaveBeenCalledWith("/channels/telegram/topics"));
    expect(container.textContent).toBe("");
  });
});
