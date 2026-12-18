import { describe, expect, it } from "vitest";
import { supersededOf } from "./SupersededMark";

describe("supersededOf", () => {
  it("is none when the field is absent or of another shape", () => {
    expect(supersededOf({})).toBeNull();
    expect(supersededOf(null)).toBeNull();
    expect(supersededOf({ superseded_suggestion: 3 })).toBeNull();
    expect(supersededOf({ superseded_suggestion: "" })).toBeNull();
    expect(supersededOf({ superseded_suggestion: {} })).toBeNull();
  });

  it("reads a string or an object suggestion with its quote", () => {
    expect(supersededOf({ superseded_suggestion: "Use B" })).toEqual({ suggestion: "Use B", quote: "" });
    expect(supersededOf({ superseded: { suggestion: "Use B", quote: "B is chosen" } })).toEqual({
      suggestion: "Use B",
      quote: "B is chosen",
    });
  });
});
