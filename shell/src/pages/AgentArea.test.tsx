import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, screen, waitFor, within } from "@testing-library/react";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
const daemon = vi.hoisted(() => ({ apiFetch: vi.fn(), apiText: vi.fn(), probeHealth: vi.fn() }));
vi.mock("../data/client", async (original) => ({ ...(await original<typeof import("../data/client")>()), ...daemon }));

import { ApiRefusal } from "../data/client";
import type { AreaSummary } from "../data/areas";
import { renderWithRouter } from "../test/harness";
import { agent } from "./agentsTestHelpers";
import { AgentArea } from "./AgentArea";

function area(slug: string, display_name: string): AreaSummary {
  return { slug, display_name, permanent: 0, trial: 0, agents: 0, study_in_flight: false, last_study_at: null };
}

const AREAS = [area("coding", "Coding"), area("review", "Review"), area("research", "Research")];
const putCalls = () => daemon.apiFetch.mock.calls.filter((call) => call[0] === "/agents/copywriter/area");

beforeEach(() => {
  daemon.apiFetch.mockReset();
  daemon.apiFetch.mockImplementation(async (path: string) => (path === "/areas" ? AREAS : undefined));
});

async function select(): Promise<HTMLSelectElement> {
  return (await screen.findByRole("combobox", { name: "Area" })) as HTMLSelectElement;
}

describe("AgentArea", () => {
  it("lists the areas plus None and shows the agent's current one", async () => {
    await renderWithRouter(<AgentArea agent={agent({ area: "review" })} />);
    const box = await select();
    await waitFor(() => expect(within(box).getAllByRole("option").map((o) => o.textContent)).toEqual(["None", "Coding", "Review", "Research"]));
    expect(box.value).toBe("review");
  });

  it("choosing an area PUTs it", async () => {
    await renderWithRouter(<AgentArea agent={agent()} />);
    const box = await select();
    await screen.findByRole("option", { name: "Coding" });
    fireEvent.change(box, { target: { value: "coding" } });
    await waitFor(() =>
      expect(daemon.apiFetch).toHaveBeenCalledWith("/agents/copywriter/area", { method: "PUT", body: '{"area":"coding"}' }),
    );
  });

  it("choosing None sends null", async () => {
    await renderWithRouter(<AgentArea agent={agent({ area: "review" })} />);
    const box = await select();
    await screen.findByRole("option", { name: "Coding" });
    fireEvent.change(box, { target: { value: "" } });
    await waitFor(() =>
      expect(daemon.apiFetch).toHaveBeenCalledWith("/agents/copywriter/area", { method: "PUT", body: '{"area":null}' }),
    );
  });

  it("keeps an unknown current slug as an option", async () => {
    await renderWithRouter(<AgentArea agent={agent({ area: "legacy" })} />);
    const box = await select();
    await screen.findByRole("option", { name: "Coding" });
    expect(box.value).toBe("legacy");
    expect(putCalls()).toHaveLength(0);
  });

  it("shows the refusal of an unknown area", async () => {
    daemon.apiFetch.mockImplementation(async (path: string) => {
      if (path === "/areas") return AREAS;
      throw new ApiRefusal(422, "unknown_area", "");
    });
    await renderWithRouter(<AgentArea agent={agent()} />);
    const box = await select();
    await screen.findByRole("option", { name: "Coding" });
    fireEvent.change(box, { target: { value: "coding" } });
    expect(await screen.findByText("unknown_area")).toBeDefined();
  });
});
