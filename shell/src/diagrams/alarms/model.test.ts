import { describe, expect, it } from "vitest";
import { buildJourney } from "../journey/model";
import { buildRoot } from "../root/model";
import { fixFor, markKey, staleMarks } from "./model";
import type { OpsSnapshot } from "../common/opsTypes";

const snapshot = (stale?: string, stageStale?: string): OpsSnapshot =>
  ({
    stages: [
      { stage: "gate", count: 1, stale: stageStale, items: [{ id: "7", kind: "run", state: "running", age_s: 9000, stale }] },
      { stage: "merge", count: 1, items: [{ id: "3", kind: "vcs_request", state: "queued", age_s: 10 }] },
    ],
  }) as unknown as OpsSnapshot;

describe("stale marks", () => {
  it("reads only the daemon's mark, never an age", () => {
    expect(staleMarks(snapshot()).size).toBe(0);
    expect(staleMarks(snapshot("gate_running_long")).get(markKey("run", "7"))).toBe("gate_running_long");
  });

  it("lets a stage mark cover its items", () => {
    expect(staleMarks(snapshot(undefined, "heavy_unavailable")).get(markKey("run", "7"))).toBe("heavy_unavailable");
  });

  it("turns the circle stuck and lists the item for the owner", () => {
    const snap = snapshot("gate_running_long");
    const root = buildRoot(buildJourney(snap), [], staleMarks(snap));
    const gate = root.nodes.find((n) => n.id === "gate");
    expect(gate?.state).toBe("stuck");
    expect(gate?.stale).toBe(1);
    expect(root.pending.map((p) => p.stale)).toEqual(["gate_running_long"]);
  });

  it("offers cancel for a git request and the controls otherwise", () => {
    expect(fixFor("vcs_request", "3")).toBe("cancel_request");
    expect(fixFor("run", "7")).toBe("open");
  });
});
