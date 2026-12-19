// §spec diagramas-vivos §7 piece B: the root scene's model.
import { describe, expect, it } from "vitest";
import type { Token } from "../journey/model";
import { buildJourney } from "../journey/model";
import { buildRoot, foldTokens, isRootStage, linkWidth, radiusFor, rootStageOf } from "./model";

const token = (id: string, state: Token["state"]): Token => ({ id, kind: "run", label: id, state, cause: null, ageS: 5 });

describe("root model", () => {
  it("has five stage circles and a separate Machine, all empty without data", () => {
    const root = buildRoot(buildJourney(null, []), []);
    expect(root.nodes.map((n) => n.id)).toEqual(["inbox", "build", "gate", "queue", "master"]);
    expect(root.machine.id).toBe("machine");
    expect(root.machine.y).toBeGreaterThan(0);
    expect(root.nodes.every((n) => n.count === 0 && n.y === 0)).toBe(true);
    expect(root.verdict).toBe("unknown");
    expect(root.pending).toEqual([]);
  });

  it("orders the stage circles left to right and links neighbours only", () => {
    const root = buildRoot(buildJourney(null, []), []);
    const xs = root.nodes.map((n) => n.x);
    expect([...xs].sort((a, b) => a - b)).toEqual(xs);
    expect(root.links.map((l) => `${l.from}>${l.to}`)).toEqual(["inbox>build", "build>gate", "gate>queue", "queue>master"]);
  });

  it("sizes a circle by its count and a link by its flow, both capped", () => {
    expect(radiusFor(0)).toBeLessThan(radiusFor(4));
    expect(radiusFor(4)).toBeLessThan(radiusFor(16));
    expect(radiusFor(10_000)).toBe(40);
    expect(linkWidth(0)).toBeLessThan(linkWidth(3));
    expect(linkWidth(100)).toBe(linkWidth(8));
  });

  it("maps journey stages onto the circles", () => {
    expect(rootStageOf("work")).toBe("build");
    expect(rootStageOf("fix")).toBe("build");
    expect(rootStageOf("postgate")).toBe("master");
    expect(rootStageOf("machine")).toBeNull();
    expect(isRootStage("gate")).toBe(true);
    expect(isRootStage("machine")).toBe(false);
  });
});

describe("foldTokens", () => {
  it("shows everything up to the limit", () => {
    const tokens = [token("a", "running"), token("b", "done")];
    expect(foldTokens(tokens, 6)).toEqual({ shown: tokens, hidden: 0 });
  });

  it("folds the rest into +k and keeps what waits on the owner in view", () => {
    const tokens = [...Array.from({ length: 8 }, (_, i) => token(`r${i}`, "running")), token("w", "waiting")];
    const { shown, hidden } = foldTokens(tokens, 4);
    expect(shown.some((t) => t.id === "w")).toBe(true);
    expect(shown.length).toBe(3);
    expect(hidden).toBe(tokens.length - 3);
  });
});
