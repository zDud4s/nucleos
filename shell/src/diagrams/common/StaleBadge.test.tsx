import { cleanup, render } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";
import { StaleBadge, isSkeletonStale } from "./StaleBadge";
import type { OpsSnapshot } from "./opsTypes";

afterEach(cleanup);

const snap = (extra: Partial<OpsSnapshot> = {}): OpsSnapshot => ({ seq: 1, stages: [], ...extra });

describe("isSkeletonStale", () => {
  it("is false without a snapshot", () => {
    expect(isSkeletonStale(null, "abc")).toBe(false);
  });
  it("is true when the snapshot says so", () => {
    expect(isSkeletonStale(snap({ skeleton_stale: true }))).toBe(true);
    expect(isSkeletonStale(snap({ skeleton_stale: false }), "x")).toBe(false);
  });
  it("is true when the diagram was drawn from another skeleton", () => {
    expect(isSkeletonStale(snap({ skeleton: "new" }), "old")).toBe(true);
    expect(isSkeletonStale(snap({ skeleton: "same" }), "same")).toBe(false);
    expect(isSkeletonStale(snap({ skeleton: "new" }))).toBe(false);
    expect(isSkeletonStale(snap(), "old")).toBe(false);
  });
});

describe("StaleBadge", () => {
  it("renders nothing when fresh", () => {
    const { container } = render(<StaleBadge stale={false} />);
    expect(container.firstChild).toBeNull();
  });
  it("renders a neutral status badge when stale", () => {
    const { getByRole } = render(<StaleBadge stale title="redrawn on next sync" />);
    const badge = getByRole("status");
    expect(badge.textContent).toBe("stale");
    expect(badge.getAttribute("title")).toBe("redrawn on next sync");
    expect(badge.getAttribute("class")).toBe("dv-stale-badge");
  });
});
