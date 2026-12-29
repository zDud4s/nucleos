import { describe, expect, it } from "vitest";
import { agentName, kindOf, shortTitle, stamp } from "./names";

const at = new Date(2027, 0, 5, 9, 7).toISOString();

describe("names", () => {
  it("reads the kind of a run off the daemon's fixed openings only", () => {
    expect(kindOf("NucleOS role instructions.\nRole: test writer")).toBe("Test writer");
    expect(kindOf("Verification ticket 41 finished")).toBe("Verify follow-up #41");
    expect(kindOf("You are a headless node of a tree")).toBe("Tree node");
    expect(kindOf("Paint the lighthouse")).toBeNull();
  });

  it("prefers the chat title, then the node title, then the kind, then the start time", () => {
    const run = { id: 1, created_at: at, prompt_excerpt: "Paint the lighthouse" };
    const facts = { partOf: { node_title: "Lamp room" }, resumed: false, first: null };
    expect(agentName({ ...run, chat_title: "Harbour chat\nmore" }, facts)).toBe("Harbour chat");
    expect(agentName(run, facts)).toBe("Lamp room");
    expect(agentName({ ...run, prompt_excerpt: "Classify this open decision" }, undefined)).toBe("Decision classifier");
    expect(agentName(run, undefined)).toBe("Agent 09:07");
  });

  it("names a resumed run after the first one of its chain", () => {
    const run = { id: 2, created_at: at, prompt_excerpt: "This run paused when it hit a limit" };
    expect(agentName(run, undefined)).toBe("Agent 09:07 (resumed)");
    expect(agentName(run, { partOf: null, resumed: true, first: "You are resolving a merge conflict" })).toBe("Merge conflict fix (resumed)");
  });

  it("drops a tree's own id and local paths from its title", () => {
    expect(shortTitle({ id: "t1", title: "t1 - Rig the mast of the spec C:\\somewhere\\mast.md" })).toBe("Rig the mast");
    expect(shortTitle({ id: "t2", title: "" })).toBe("t2");
  });

  it("reads a time without a zone as UTC", () => {
    expect(stamp("2027-01-05T10:00:00")).toBe(stamp("2027-01-05T10:00:00Z"));
    expect(stamp(null)).toBeNull();
  });
});
