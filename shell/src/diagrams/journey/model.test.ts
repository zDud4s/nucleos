// §spec diagramas-vivos D1: stage folding and link geometry.
import { describe, expect, it } from "vitest";
import { isOctilinear } from "../common/encoding";
import type { OpsSnapshot, OpsTransition } from "../common/opsTypes";
import { cometPoints, pullLinks, stageLinks } from "./layout";
import { buildJourney, causeWord, formatAge, stateKey, type Journey, type StageId } from "./model";

const snapshot: OpsSnapshot = {
  seq: 1,
  stages: [
    { stage: "runs", count: 2, oldest_age_s: 7200, items: [
      { id: "r1", kind: "run", state: "running", age_s: 30 },
      { id: "r2", kind: "run", state: "waiting_slot", age_s: 7200 },
    ] },
    { stage: "vcs_requests", count: 1, items: [{ id: "v1", kind: "vcs", state: "awaiting_owner", age_s: 600 }] },
    { stage: "gate", count: 2, items: [
      { id: "land-owner-v1", kind: "decision", state: "open", age_s: 600 },
      { id: "g1", kind: "run", state: "verifying", age_s: 5 },
    ] },
  ],
};

const view = (journey: Journey, id: StageId) => journey.stages.find((s) => s.def.id === id)!;

const row = (over: Partial<OpsTransition>): OpsTransition => ({
  seq: 2, entity_kind: "run", id: "r1", from: "work", to: "gate", cause: null, run_id: null, at: "2026-12-15T00:00:00Z", ...over,
});

describe("journey model", () => {
  it("puts each live item in its stage, with count and oldest age", () => {
    const journey = buildJourney(snapshot);
    expect(view(journey, "work").count).toBe(2);
    expect(view(journey, "work").oldestAgeS).toBe(7200);
    expect(view(journey, "work").tokens.find((t) => t.id === "r2")).toMatchObject({ state: "neutral", cause: "slot" });
    expect(view(journey, "work").tokens.find((t) => t.id === "r1")?.cause).toBeNull();
    expect(view(journey, "request")).toMatchObject({ observed: false, count: 0, oldestAgeS: null });
  });

  it("draws the daemon's stages always, and any other only once the data names it", () => {
    const ids = (j: Journey) => j.stages.map((s) => s.def.id);
    expect(ids(buildJourney(null))).toEqual(["request", "work", "merge", "postgate", "held", "incident"]);
    const named = buildJourney({
      seq: 1,
      stages: [
        { stage: "machine", count: 0, items: [] },
        { stage: "waiting", count: 1, items: [{ id: "w1", kind: "run", state: "queued" }] },
      ],
    });
    expect(view(named, "machine")).toMatchObject({ observed: true, count: 0 });
    expect(view(named, "waiting").count).toBe(1);
    // Whole ids, not substrings: the daemon's own "postgate" contains "gate".
    const ends = stageLinks(named).flatMap((link) => link.key.split(">"));
    for (const id of ["machine", "waiting", "spec", "gate", "master", "fix"]) expect(ends).not.toContain(id);
  });

  it("counts a parked merge once though it is reported twice", () => {
    const journey = buildJourney(snapshot);
    expect(view(journey, "gate").count).toBe(1);
    expect(journey.awaiting.map((t) => t.id)).toEqual(["v1"]);
  });

  it("lists a run awaiting approval once though two stages hold it", () => {
    const item = { id: "r9", kind: "run", state: "awaiting_approval", age_s: 60 };
    const journey = buildJourney({
      seq: 1,
      stages: [
        { stage: "runs", count: 1, items: [item] },
        { stage: "waiting", count: 1, items: [item] },
      ],
    });
    expect(journey.awaiting.map((t) => t.id)).toEqual(["r9"]);
  });

  it("shows a stage it does not know instead of dropping it", () => {
    const journey = buildJourney({ seq: 1, stages: [{ stage: "ingest", count: 1, items: [{ id: "x", kind: "x", state: "queued" }] }] });
    expect(view(journey, "other").count).toBe(1);
    expect(buildJourney(snapshot).stages.some((s) => s.def.id === "other")).toBe(false);
  });

  it("folds transitions: arrival, move, wait and end", () => {
    const moved = buildJourney(snapshot, [row({})]);
    expect(view(moved, "work").count).toBe(1);
    expect(view(moved, "gate").tokens.map((t) => t.id)).toContain("r1");

    const waiting = buildJourney(snapshot, [row({ to: "awaiting_approval" })]);
    expect(view(waiting, "work").tokens[0]).toMatchObject({ id: "r1", state: "waiting", cause: "approval" });

    const ended = buildJourney(snapshot, [row({ to: "done" })]);
    expect(view(ended, "work").count).toBe(1);

    const arrived = buildJourney(snapshot, [row({ id: "r9", from: null, to: "spec" })]);
    expect(view(arrived, "spec")).toMatchObject({ observed: true, count: 1 });
  });

  it("does not cross-link the same id of different kinds", () => {
    const snap: OpsSnapshot = {
      seq: 1,
      stages: [
        { stage: "runs", count: 1, items: [{ id: "5", kind: "run", state: "running", age_s: 1 }] },
        { stage: "vcs_requests", count: 1, items: [{ id: "5", kind: "vcs_request", state: "queued", age_s: 1 }] },
      ],
    };
    const journey = buildJourney(snap, [row({ id: "5", entity_kind: "vcs_request", from: "merge", to: "master" })]);
    expect(view(journey, "work").tokens.map((t) => t.kind)).toEqual(["run"]);
    expect(view(journey, "merge").count).toBe(0);
    expect(view(journey, "master").tokens.map((t) => t.kind)).toEqual(["vcs_request"]);
  });

  // The daemon's "waiting" stage repeats what the run and merge stages already hold.
  const twice: OpsSnapshot = {
    seq: 1,
    stages: [
      { stage: "run", count: 1, items: [{ id: "5", kind: "run", state: "awaiting_approval", age_s: 90 }] },
      { stage: "merge", count: 1, items: [{ id: "5", kind: "vcs_request", state: "awaiting_owner", age_s: 60 }] },
      { stage: "waiting", count: 3, oldest_age_s: 90, items: [
        { id: "5", kind: "run", state: "awaiting_approval", age_s: 90 },
        { id: "5", kind: "vcs_request", state: "awaiting_owner", age_s: 60 },
        { id: "7", kind: "proposal", state: "awaiting_approval", age_s: 10 },
      ] },
    ],
  };
  const kinds = (tokens: Journey["awaiting"]) => tokens.map((t) => `${t.kind} ${t.id}`);

  it("lists one thing once when the waiting stage repeats it, keeping it in its own stage", () => {
    const journey = buildJourney(twice);
    expect(kinds(journey.awaiting)).toEqual(["run 5", "vcs_request 5", "proposal 7"]);
    expect(view(journey, "work")).toMatchObject({ count: 1, tokens: [{ state: "waiting", cause: "approval" }] });
    expect(view(journey, "merge")).toMatchObject({ count: 1, tokens: [{ state: "waiting", cause: "decision" }] });
    expect(view(journey, "other").count).toBe(1);
    expect(kinds(view(journey, "other").tokens)).toEqual(["proposal 7"]);
  });

  it("prefers the known stage whatever the order, and keeps the wait only one copy carries", () => {
    const journey = buildJourney({
      seq: 1,
      stages: [
        { stage: "waiting", count: 1, items: [{ id: "5", kind: "run", state: "awaiting_approval" }] },
        { stage: "run", count: 1, items: [{ id: "5", kind: "run", state: "running" }] },
      ],
    });
    expect(view(journey, "work")).toMatchObject({ count: 1, tokens: [{ state: "waiting", cause: "approval" }] });
    expect(journey.stages.some((s) => s.def.id === "other")).toBe(false);
  });

  it("moves or ends the only copy on a later transition", () => {
    const ended = buildJourney(twice, [row({ id: "5", to: "done" })]);
    expect(kinds(ended.awaiting)).toEqual(["vcs_request 5", "proposal 7"]);
    expect(view(ended, "work").count).toBe(0);

    const resumed = buildJourney(twice, [row({ id: "5", from: "awaiting_approval", to: "running" })]);
    expect(kinds(resumed.awaiting)).toEqual(["vcs_request 5", "proposal 7"]);
    expect(view(resumed, "work").tokens).toMatchObject([{ id: "5", state: "running" }]);
  });

  it("counts a parked merge once when the waiting stage and its decision both repeat it", () => {
    const journey = buildJourney({
      seq: 1,
      stages: [
        ...snapshot.stages,
        { stage: "waiting", count: 1, items: [{ id: "v1", kind: "vcs", state: "awaiting_owner", age_s: 600 }] },
      ],
    });
    expect(journey.awaiting.map((t) => t.id)).toEqual(["v1"]);
    expect(view(journey, "merge").count).toBe(1);
    expect(view(journey, "gate").count).toBe(1);
    expect(journey.stages.some((s) => s.def.id === "other")).toBe(false);
  });

  it("reads states by whole words", () => {
    expect(stateKey("covered")).toBe("neutral");
    expect(stateKey("master_red")).toBe("red");
    expect(stateKey("awaiting_slot")).toBe("neutral");
    expect(causeWord("running")).toBeNull();
    expect(causeWord("blocked")).toBe("dependency");
    expect(formatAge(30)).toBe("now");
    expect(formatAge(7200)).toBe("2h");
  });
});

describe("journey layout", () => {
  it("draws only octilinear links, and pulls every waiting stage", () => {
    const journey = buildJourney(snapshot, [row({ id: "i1", from: null, to: "incident" })]);
    const links = [...stageLinks(journey), ...pullLinks(journey)];
    for (const link of links) expect(isOctilinear(link.points), link.key).toBe(true);
    expect(pullLinks(journey).map((l) => l.key)).toEqual(["merge>awaiting"]);
    expect(links.filter((l) => l.blocked).map((l) => l.key)).toEqual(["merge>postgate"]);
  });

  it("sends a comet only along a drawn link", () => {
    const journey = buildJourney(snapshot);
    expect(cometPoints(journey, row({}))).not.toBeNull();
    expect(cometPoints(journey, row({ to: "awaiting_owner" }))).not.toBeNull();
    expect(cometPoints(journey, row({ to: "done" }))).toBeNull();
    expect(cometPoints(journey, row({ from: null, to: "work" }))).toBeNull();
  });
});
