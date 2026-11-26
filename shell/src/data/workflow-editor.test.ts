// §spec editor-visual-de-workflows
import { describe, expect, it } from "vitest";
import { ApiRefusal } from "./client";
import { isRevisionConflict, problemsFromRefusal } from "./workflow-editor";

function refusal(status: number, code: string, body: unknown): ApiRefusal {
  return new ApiRefusal(status, code, code, body);
}

describe("refusal helpers", () => {
  it("reads problems off a 422 only", () => {
    const errors = [{ node: "a", message: "bad" }];
    expect(problemsFromRefusal(refusal(422, "invalid_graph", { errors }))).toEqual(errors);
    expect(problemsFromRefusal(refusal(409, "revision_conflict", { errors }))).toEqual([]);
    expect(problemsFromRefusal(new Error("x"))).toEqual([]);
  });

  it("recognises a revision conflict", () => {
    expect(isRevisionConflict(refusal(409, "revision_conflict", {}))).toBe(true);
    expect(isRevisionConflict(refusal(409, "adopted", {}))).toBe(false);
  });
});
