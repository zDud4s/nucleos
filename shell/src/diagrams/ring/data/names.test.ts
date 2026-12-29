import { describe, expect, it } from "vitest";
import { nameOf, plain, words } from "./names";

describe("names", () => {
  it("takes the words of an id without prefix, date or suffix", () => {
    expect(words("spec/2026-01-02-fast-lane-design")).toBe("Fast lane");
    expect(words("cleanup_pass-2026-01-02c")).toBe("Cleanup pass");
  });

  it("reads a title, with the heading when there is one", () => {
    expect(nameOf({ title: "Finish spec 2026-01-02-fast-lane-design" }, "t")).toBe("Fast lane");
    expect(nameOf({ title: "Finish spec x" }, "t", () => "The fast lane")).toBe("The fast lane");
  });

  it("makes a ticket or a merge conflict readable", () => {
    expect(nameOf({ title: "Fix ticket #12: fix: retry the up", goal: "Fix ticket #12: retry the upload twice\nmore" }, "t")).toBe(
      "Retry the up (ticket 12)",
    );
    expect(nameOf({ title: "fix: retry the up", goal: "Fix ticket #12: retry the upload twice" }, "t")).toBe("Retry the upload twice");
    expect(nameOf({ title: "merge master into fix/old-thing conflicts" }, "t")).toBe("Merge conflict: old thing");
  });

  it("never says gate", () => {
    expect(plain("Gate: the gates of a gate, not an agregate")).toBe("Checks: the checks of a check, not an agregate");
  });
});
