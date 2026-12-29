import { expect, it } from "vitest";
import { CheckStore } from "./checks";

it("reads a worktree with a check in the queue before the others, and those in order after it", () => {
  const checks = new CheckStore();
  for (const at of ["C:/w/a", "C:/w/b"]) checks.wantOnce(at);
  const queue = [{ unit: 1, status: "running", worktree: "\\\\?\\C:\\w\\b" }];
  const first = checks.next(queue)!;
  expect(first).toBe("C:/w/b");
  checks.sent(first);
  expect(checks.next(queue)).toBe("C:/w/a");
});
