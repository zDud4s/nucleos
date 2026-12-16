import { cleanup, render, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";
import type { OpsSnapshot, OpsTransition } from "../common/opsTypes";
import { Capacity } from "./Capacity";

const snapshot: OpsSnapshot = {
  seq: 1,
  stages: [{ stage: "merge", count: 1, items: [{ id: "7", kind: "vcs_request", state: "running", label: "merge a" }] }],
};

const returned: OpsTransition = {
  seq: 2,
  entity_kind: "vcs_request",
  id: "7",
  from: "running",
  to: "queued",
  cause: "requeue_after_moved_target",
  run_id: null,
  at: "2026-12-15T00:00:00Z",
};

const fetcher = (path: string): Promise<unknown> =>
  Promise.resolve(path === "/ops/heavy" ? { queue: 2, slots: { total: 3, free: 3 }, locks: [] } : { stages: [] });

const broken = (): Promise<unknown> => Promise.reject(new Error("no route"));

afterEach(cleanup);

describe("Capacity", () => {
  it("draws three queues with the broker's occupancy and its free slots", async () => {
    const { container } = render(<Capacity snapshot={snapshot} fetcher={fetcher} />);
    await waitFor(() => expect(container.querySelector('[data-occupancy="heavy"]')?.textContent).toContain("0 / 3"));
    expect([...container.querySelectorAll("[data-queue]")].map((q) => q.getAttribute("data-queue"))).toEqual([
      "heavy",
      "verify",
      "merge",
    ]);
    expect(container.querySelectorAll("[data-free]")).toHaveLength(3);
    expect(container.querySelector('[data-queued="2"]')).not.toBeNull();
  });

  it("explains through tips, never a native title", () => {
    const { container } = render(<Capacity snapshot={snapshot} fetcher={broken} />);
    expect(container.querySelector("title, [title]")).toBeNull();
    expect(container.querySelector('[data-unit="7"] [role="img"]')?.getAttribute("aria-label")).toBe("merge a");
    expect(container.querySelector('[data-occupancy="merge"]')?.textContent).toBe("1 running");
  });

  it("shows the way back and why, without an arrowhead", () => {
    const { container } = render(<Capacity snapshot={snapshot} recent={[returned]} fetcher={fetcher} />);
    expect(container.querySelector('[data-return="7"]')?.textContent).toContain("target moved");
    expect(container.querySelector("marker, [marker-end], [marker-start]")).toBeNull();
  });

  it("says so when the broker status cannot be read", async () => {
    const { container, findByText } = render(<Capacity snapshot={null} fetcher={broken} />);
    expect(await findByText("status unavailable")).toBeDefined();
    expect(container.querySelectorAll("[data-unit]")).toHaveLength(0);
  });
});
