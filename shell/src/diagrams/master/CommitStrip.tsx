import { Glyph, LinkPath, OuterArc, hueFor, type StateKey } from "../common";
import type { Commit, CommitMark } from "./model";

const GAP = 84;
const PAD = 44;
const R = 11;
const CY = 30;
const HEIGHT = 76;

const HUE_OF: Record<CommitMark, StateKey> = {
  green: "done",
  red: "red",
  inconclusive: "neutral",
  running: "running",
  covered: "neutral",
  unmeasured: "neutral",
};

/** `?` is "not proved": an inconclusive probe, or a tip that a green elsewhere covers. */
const GLYPH_OF: Partial<Record<CommitMark, "done" | "failed" | "question">> = {
  green: "done",
  red: "failed",
  inconclusive: "question",
  covered: "question",
};

const WORD_OF: Record<CommitMark, string> = {
  green: "green",
  red: "red",
  inconclusive: "inconclusive",
  running: "running",
  covered: "covered, never tested",
  unmeasured: "not measured",
};

export function CommitStrip({ commits }: { commits: Commit[] }) {
  const width = PAD * 2 + GAP * Math.max(0, commits.length - 1);
  const x = (i: number) => PAD + GAP * i;
  return (
    <svg
      role="img"
      aria-label="Commits from last green to tip"
      width={width}
      height={HEIGHT}
      viewBox={`0 0 ${width} ${HEIGHT}`}
    >
      {commits.slice(1).map((commit, i) => (
        <LinkPath key={commit.sha} from={{ x: x(i) + R, y: CY }} to={{ x: x(i + 1) - R, y: CY }} />
      ))}
      {commits.map((commit, i) => {
        const hue = hueFor(HUE_OF[commit.mark]);
        const glyph = GLYPH_OF[commit.mark];
        const role = commit.roles[commit.roles.length - 1];
        return (
          <g key={commit.sha} data-commit={commit.sha} data-mark={commit.mark} data-culprit={commit.culprit}>
            <title>{`${commit.sha} · ${commit.roles.join(", ")} · ${WORD_OF[commit.mark]}${
              commit.culprit ? " · culprit" : commit.candidate ? " · candidate" : ""
            }`}</title>
            <circle cx={x(i)} cy={CY} r={R} fill="none" stroke={hue} strokeWidth={2} />
            {commit.mark === "running" ? (
              <OuterArc cx={x(i)} cy={CY} r={R + 5} state="running" kind="track" working="segment" />
            ) : null}
            {glyph ? <Glyph x={x(i)} y={CY} kind={glyph} /> : null}
            <text x={x(i)} y={CY + 30} textAnchor="middle" fontSize={11} fill="currentColor">
              {commit.culprit ? "culprit" : role}
            </text>
          </g>
        );
      })}
    </svg>
  );
}
