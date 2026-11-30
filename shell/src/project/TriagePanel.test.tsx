// §spec mapa-do-projeto
import { describe, expect, it, vi } from "vitest";
import { fireEvent, screen, waitFor, within } from "@testing-library/react";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
const daemon = vi.hoisted(() => ({ apiFetch: vi.fn(), apiText: vi.fn(), probeHealth: vi.fn() }));
vi.mock("../data/client", async (original) => ({
  ...(await original<typeof import("../data/client")>()),
  ...daemon,
}));

import type {
  Age,
  Anchor,
  Anchored,
  Held,
  Junction,
  Recency,
  Silencing,
  TriageCounts,
  TriageReport,
} from "../data/project-map";
import { renderWithQuery } from "../test/harness";
import { TriagePanel } from "./TriagePanel";

/** One approved decision nobody has stamped, which is the only kind this panel ever draws. */
function anchored(overrides: Partial<Anchored> = {}): Anchored {
  return {
    decision_id: 1,
    ordinal: 1,
    spec_slug: "2026-08-24-mapa-do-projeto-design",
    section: "§6 O papel do modelo",
    text: "O modelo e compressor e triador, nunca certificador.",
    kind: "character",
    anchor: "ambiguous",
    modules: ["core/src/map/triage.rs"],
    foreign: [],
    // Nobody has written down which files this decision's code is, which is every
    // decision on day one and the state each of these fixtures is about.
    record: null,
    ...overrides,
  };
}

function held(overrides: Partial<Held> = {}): Held {
  return {
    decision_id: 1,
    judgement: "flagged",
    reason: "O modulo cita a seccao e nao faz o que a decisao diz.",
    model: "cloud",
    computed_at: "2026-08-26T09:00:00Z",
    inputs_digest: "abc123",
    // Computed by the núcleo; a fixture sets it rather than deriving it from `reason`, which would
    // be a second spelling of `DAEMON_MARK`.
    machine_written: false,
    checked: true,
    ...overrides,
  };
}

function silencing(overrides: Partial<Silencing> = {}): Silencing {
  return {
    decision_id: 1,
    spec_slug: "2026-08-24-mapa-do-projeto-design",
    section: "§6 O papel do modelo",
    text: "O modelo e compressor e triador, nunca certificador.",
    reason: "Vi o modulo e bate certo com a decisao.",
    model: "cloud",
    computed_at: "2026-08-26T09:00:00Z",
    retired: false,
    ...overrides,
  };
}

function report(overrides: Partial<TriageReport> = {}): TriageReport {
  return {
    in_scope: 0,
    already_current: 0,
    judged: 0,
    unreadable: 0,
    unanswered: 0,
    vanished: 0,
    left_over: 0,
    unreadable_anchors: 0,
    ...overrides,
  };
}

function junction(decisions: Anchored[]): Junction {
  const held = (anchor: Anchor) => decisions.filter((row) => row.anchor === anchor).length;
  return {
    decisions,
    unclaimed: [],
    unmatched: [],
    counts: {
      decisions: decisions.length,
      declared: held("declared"),
      ambiguous: held("ambiguous"),
      silent: held("silent"),
      unnumbered: held("unnumbered"),
      unclaimed: 0,
      unmatched: 0,
    },
  };
}

/**
 * §5.3's `K` and `J`, **tallied from the judgements the fixture actually holds** and never handed
 * in.
 *
 * This mirrors `map_triage::reconcile`: every decision nobody has stamped falls in exactly one of
 * `flagged`, `silenced` and `untriaged`, and `unseen` is the last two added up. A free-form tally
 * would make the debt test below prove nothing.
 */
function tally(rows: Row[], lapsed = 0): TriageCounts {
  const judgements = rows.flatMap((pair) => (pair.held === undefined ? [] : [pair.held]));
  const inJudgement = (judgement: Held["judgement"]) =>
    judgements.filter((one) => one.judgement === judgement).length;
  const flagged = inJudgement("flagged");
  const silenced = inJudgement("silenced");
  const untriaged = rows.length - judgements.length;
  return {
    flagged,
    silenced,
    untriaged,
    unseen: silenced + untriaged,
    waiting: lapsed + flagged,
    unchecked: judgements.filter((one) => !one.checked).length,
  };
}

interface Row {
  row: Anchored;
  held?: Held;
}

interface Open {
  rows?: Row[];
  /** Which window the walk saw, and where each decision fell in it. */
  recency?: Recency;
  /** §6.2's pile, as its own route answers it. */
  pile?: Silencing[];
  /**
   * The uncapped size of that pile. Defaults to what was handed in: every fixture writes fewer
   * rows than the daemon's cap, so a differing total has to be asked for.
   */
  pileTotal?: number;
  /** When the triager last answered here. `null` is *never run*. */
  lastTriagedAt?: string | null;
  /** What the run comes back with when the button is pressed. */
  answer?: TriageReport;
  /** Stamps that lapsed — invisible to this panel, and part of `waiting`. */
  lapsed?: number;
}

function open(options: Open = {}) {
  const rows = options.rows ?? [];
  const triage: Record<string, Held> = {};
  for (const { row, held } of rows) {
    if (held !== undefined) triage[String(row.decision_id)] = { ...held, decision_id: row.decision_id };
  }

  const recency: Recency = options.recency ?? {
    window: 200,
    ages: Object.fromEntries(rows.map(({ row }) => [String(row.decision_id), { state: "older" }])),
  };

  daemon.apiFetch.mockReset();
  daemon.apiFetch.mockImplementation(async (path: string) => {
    if (path.endsWith("/map/silenced")) {
      const rows = options.pile ?? [];
      return { rows, total: options.pileTotal ?? rows.length };
    }
    if (path.endsWith("/map/triage")) return options.answer ?? report();
    throw new Error(`no fixture for ${path}`);
  });

  return renderWithQuery(
    <TriagePanel
      projectId="nucleos"
      junction={junction(rows.map((pair) => pair.row))}
      triage={triage}
      counts={tally(rows, options.lapsed ?? 0)}
      recency={recency}
      lastTriagedAt={
        options.lastTriagedAt === undefined
          ? rows.some((pair) => pair.held !== undefined)
            ? "2026-08-26T09:00:00Z"
            : null
          : options.lastTriagedAt
      }
    />,
  );
}

/** The run, pressed and waited for — every report assertion needs it first. */
async function run() {
  fireEvent.click(screen.getByRole("button", { name: /Run the triager with the cloud brain/ }));
  await waitFor(() => expect(screen.getByLabelText("What the run did")).toBeTruthy());
}

const moved = (at: number): Age => ({ state: "moved", at });

describe("what the triager thought, and what it never gets to decide", () => {
  /**
   * §5.1 names four derived states and this panel owns two of them. They are told apart on screen
   * and (§6.1) *silenciado* may never read as done. The other two are drawn by `JunctionPanel`.
   */
  it("draws flagged and silenced apart, and never draws a silence as done", () => {
    open({
      rows: [
        {
          row: anchored({ decision_id: 1, section: "§6 O papel do modelo" }),
          held: held({ judgement: "flagged", reason: "Isto contradiz o que o codigo faz." }),
        },
        {
          row: anchored({ decision_id: 2, section: "§8 A ancora" }),
          held: held({ judgement: "silenced", reason: "Bate certo com o modulo." }),
        },
      ],
    });

    const flagged = screen.getByLabelText("Decisions the triager flagged");
    const silenced = screen.getByLabelText("Decisions the triager silenced");
    expect(within(flagged).getByText(/§6 O papel do modelo/)).toBeTruthy();
    expect(within(silenced).getByText(/§8 A ancora/)).toBeTruthy();
    // Each pile in its own list, or the two states are one pile with two labels.
    expect(within(flagged).queryByText(/§8 A ancora/)).toBeNull();
    expect(within(silenced).queryByText(/§6 O papel do modelo/)).toBeNull();

    // A silence is a claim about the triager and never the code; say so in words, not a colour.
    expect(screen.getByTitle(/nobody looked/)).toBeTruthy();
    expect(screen.getByText(/not green/i)).toBeTruthy();
    // No word on this panel may report a silence as a verdict.
    const silencedText = silenced.textContent ?? "";
    expect(silencedText).not.toMatch(/\bdone\b|\bsettled\b|\bapproved\b/i);
  });

  /**
   * §6.2: the pile is readable with each silencing's reason and model; a triager bug is only
   * fixable if visible (§13). A reason behind a hover is a bug report nobody reads.
   */
  it("puts the reason and the model on the row, with nothing to click", () => {
    const { container } = open({
      rows: [
        {
          row: anchored({ decision_id: 1 }),
          held: held({ judgement: "silenced", reason: "Bate certo com o modulo.", model: "local" }),
        },
      ],
    });

    expect(screen.getByText("Bate certo com o modulo.")).toBeTruthy();
    expect(screen.getByText(/Said by the local brain/)).toBeTruthy();
    // Not behind a disclosure, and not in a `title`.
    expect(container.querySelector("details")).toBeNull();
    expect(container.querySelector('[title="Bate certo com o modulo."]')).toBeNull();
  });

  /**
   * A reason opening `nucleos:` was written by this daemon, not a model: the record of an answer
   * nobody could parse. `map_triage.model` names the brain that **answered**, so presenting the
   * sentence under that name unqualified would attribute a failure note to the model (§6.2).
   */
  it("says when the daemon wrote a reason, and never attributes it to the model", () => {
    open({
      rows: [
        {
          row: anchored({ decision_id: 1 }),
          held: held({
            judgement: "flagged",
            reason: "nucleos: o modelo respondeu e ninguem conseguiu ler a resposta.",
            model: "cloud",
            machine_written: true,
          }),
        },
      ],
    });

    const row = within(screen.getByLabelText("Decisions the triager flagged")).getByRole("listitem");
    expect(within(row).getByText(/written by NucleOS/i)).toBeTruthy();
    // The model is still named (in the title), but never as the author.
    expect(within(row).getByTitle(/cloud brain answered/)).toBeTruthy();
    expect(row.textContent ?? "").not.toMatch(/cloud said/i);
  });

  /**
   * `checked: false` means the digest could not be **computed**, never that it failed to match.
   * That is neither *still stands* nor *has expired*; dropping the row is the worse guess, since
   * it turns a real judgement into "nobody ever looked" whenever git hiccups.
   */
  it("says a judgement could not be re-checked, and neither hides it nor shows it as verified", () => {
    open({
      rows: [
        {
          row: anchored({ decision_id: 1, section: "§7 O carimbo" }),
          held: held({ judgement: "flagged", checked: false }),
        },
      ],
    });

    const row = within(screen.getByLabelText("Decisions the triager flagged")).getByRole("listitem");
    expect(within(row).getByText(/§7 O carimbo/)).toBeTruthy();
    expect(within(row).getByText(/could not re-check/i)).toBeTruthy();
    expect(row.textContent ?? "").not.toMatch(/verified|confirmed/i);
  });

  /**
   * §10 offers this ordering as a fact of git, so say how far git looked: anchors last moved a
   * thousand commits ago and anchors that never moved sort the same.
   */
  it("says how far back the ordering can see", () => {
    open({
      rows: [{ row: anchored({ decision_id: 1 }), held: held() }],
      recency: { window: 200, ages: { "1": moved(1_756_200_000) } },
    });

    expect(screen.getByText(/last 200 commits/)).toBeTruthy();
  });

  /**
   * Many decisions share one timestamp, and a flat ranked list would imply an ordering that is not
   * there. The cause is §8: while citations are ambiguous an anchor set is every module citing that
   * section *number* across all documents, so the newest of many files is always recent.
   */
  it("draws a tie in recency as a tie", () => {
    open({
      rows: [
        { row: anchored({ decision_id: 1, section: "§1 alfa" }), held: held({ decision_id: 1 }) },
        { row: anchored({ decision_id: 2, section: "§2 beta" }), held: held({ decision_id: 2 }) },
        { row: anchored({ decision_id: 3, section: "§3 gama" }), held: held({ decision_id: 3 }) },
      ],
      recency: {
        window: 200,
        ages: { "1": moved(1_756_200_000), "2": moved(1_756_200_000), "3": moved(1_756_100_000) },
      },
    });

    // The two that moved together are announced as tied, not as merely adjacent.
    expect(screen.getByText(/2 .*moved at the same moment/)).toBeTruthy();
    expect(screen.getByTitle(/Nothing here orders them/)).toBeTruthy();
  });

  /**
   * `ForeignOnly` is *no readable module names this, and code this map cannot parse does*. It must
   * not read as *nothing implements this* (the failure `Structure::foreign` exists to prevent).
   */
  it("does not read a decision only the sidecars name as one nothing implements", () => {
    open({
      rows: [
        {
          row: anchored({ decision_id: 1, modules: [], foreign: ["sidecars/web/main.go"] }),
          held: held(),
        },
      ],
      recency: { window: 200, ages: { "1": { state: "foreign_only" } } },
    });

    const band = screen.getByText(/cannot read/i);
    expect(band).toBeTruthy();
    const whole = screen.getByLabelText("The triager").textContent ?? "";
    expect(whole).not.toMatch(/nothing implements|nothing names them|no code at all/i);
  });

  /**
   * `left_over` is the field the report exists for. The batch is capped and normally saturated, so
   * a run that truncated silently would read as *covered everything* (§1's failure).
   */
  it("states what the run left over, whether or not anything was left over", async () => {
    open({ answer: report({ in_scope: 40, judged: 20, left_over: 17 }) });
    await run();
    expect(screen.getByText(/17 .*the batch cap stopped/)).toBeTruthy();
  });

  it("says so plainly when nothing was left over", async () => {
    open({ answer: report({ in_scope: 3, judged: 3 }) });
    await run();
    expect(screen.getByText(/Nothing was left over/)).toBeTruthy();
  });

  /**
   * "Nothing happened" and "everything was up to date" are different facts about a project; a
   * run reporting only its successes makes the second look like the first.
   */
  it("tells a run that found nothing stale apart from a run with nothing to look at", async () => {
    const current = open({ answer: report({ in_scope: 12, already_current: 12 }) });
    await run();
    expect(screen.getByText(/already carried a judgement/)).toBeTruthy();
    expect(screen.queryByText(/every approved decision already carries a verdict of yours/)).toBeNull();
    current.unmount();

    open({ answer: report({ in_scope: 0 }) });
    await run();
    expect(screen.getByText(/every approved decision already carries a verdict of yours/)).toBeTruthy();
  });

  /**
   * **The line the triage feature turns on.** §5.1: a silence is still debt nobody has given a
   * verdict on, and §5.3 authorises exactly one departure from `K`, about the flagged.
   *
   * The two fixtures differ **only** in whether the triager silenced, and the printed number may
   * not move. A panel printing `untriaged` instead of `unseen` fails here and looks correct on
   * screen.
   */
  it("does not shrink the number nobody has looked at when the triager silences", () => {
    // Read off the one sentence that carries the debt, not the whole panel: a silenced pile prints
    // its own count above, and a regex over the section text would match that one instead.
    const debt = () => screen.getByText(/nobody has ever given a verdict on/).textContent ?? "";

    const backlog = [1, 2, 3, 4, 5].map((id) => ({ row: anchored({ decision_id: id }) }));
    const untouched = open({ rows: backlog });
    expect(debt()).toMatch(/^5 decisions nobody has ever given a verdict on\./);
    untouched.unmount();

    open({
      rows: backlog.map(({ row }) => ({
        row,
        held: held({ decision_id: row.decision_id, judgement: "silenced" }),
      })),
    });
    expect(debt()).toMatch(/^5 decisions nobody has ever given a verdict on\./);
  });

  /**
   * `unchecked` is a subset of `flagged + silenced`, not of the debt, so a project whose every
   * judgement is a flag has `unseen` at zero and can still hold judgements nobody could re-verify.
   * That number may not vanish because a different one is zero.
   */
  it("still says how many judgements went unchecked when there is no debt at all", () => {
    open({
      rows: [
        {
          row: anchored({ decision_id: 1 }),
          held: held({ judgement: "flagged", checked: false }),
        },
      ],
    });

    expect(screen.getByText(/1 of the judgements above could not be re-checked/)).toBeTruthy();
  });

  /**
   * §12 refuses coverage as a percentage outright; a bar or a ring is the same collapse with no
   * digits.
   */
  it("shows no percentage, no bar and no score", async () => {
    const { container } = open({
      rows: [
        { row: anchored({ decision_id: 1 }), held: held({ judgement: "flagged" }) },
        {
          row: anchored({ decision_id: 2 }),
          held: held({ decision_id: 2, judgement: "silenced" }),
        },
        { row: anchored({ decision_id: 3 }) },
      ],
      answer: report({ in_scope: 3, judged: 3 }),
    });
    await run();

    expect(container.textContent ?? "").not.toContain("%");
    expect(container.querySelector("progress")).toBeNull();
    expect(container.querySelector("meter")).toBeNull();
    expect(screen.queryAllByRole("progressbar")).toHaveLength(0);
  });

  /**
   * An empty pile under a heading is indistinguishable from a pile the triager looked at and found
   * nothing in; say it never ran.
   */
  it("says plainly when the triager has never run here", async () => {
    open({ rows: [{ row: anchored({ decision_id: 1 }) }], lastTriagedAt: null });

    await waitFor(() =>
      expect(screen.getByText(/The triager has never run on this project/)).toBeTruthy(),
    );
    expect(screen.queryByLabelText("Decisions the triager flagged")).toBeNull();
    expect(screen.queryByLabelText("Decisions the triager silenced")).toBeNull();
  });

  /**
   * `triage` and its counts both describe what is true NOW: a run whose answers have since gone
   * stale empties them, and inferring *never run* from that would be wrong. `last_triaged_at` is
   * unfiltered by staleness on purpose, so the panel can tell the two fixtures apart.
   */
  it("does not call a project with nothing current un-triaged", async () => {
    const never = open({ rows: [{ row: anchored({ decision_id: 1 }) }], lastTriagedAt: null });
    expect(screen.getByText(/The triager has never run on this project/)).toBeTruthy();
    never.unmount();

    // Same empty piles (every answer has gone stale), different fact.
    open({ rows: [{ row: anchored({ decision_id: 1 }) }], lastTriagedAt: "2026-08-26T09:00:00Z" });
    expect(screen.queryByText(/The triager has never run on this project/)).toBeNull();
    expect(screen.getByText(/The triager last answered/)).toBeTruthy();
  });

  /**
   * §6.2 asks for the reason of **every** silencing, and the map's own `triage` deliberately drops
   * three kinds: decision stamped since, code moved since, decision retired. Each is worth
   * **more** afterwards, so the pile has its own route and the panel reads it.
   */
  it("shows a silencing the map itself no longer holds, and says why it is there", async () => {
    open({
      rows: [{ row: anchored({ decision_id: 1 }) }],
      pile: [
        silencing({ decision_id: 9, section: "§4 Fabricar a camada", retired: true }),
      ],
    });

    const record = await screen.findByLabelText("Silencings this map no longer holds");
    expect(within(record).getByText(/§4 Fabricar a camada/)).toBeTruthy();
    expect(within(record).getByText(/retired/i)).toBeTruthy();
  });

  /**
   * **The daemon caps this pile, and a cap nobody is told about is a silent truncation.** The
   * table is append-only, so the route answers the newest page and the uncapped total; the
   * remainder is said whether or not there is one.
   */
  it("says how much of the record this reading is not", async () => {
    open({
      rows: [{ row: anchored({ decision_id: 1 }) }],
      pile: [silencing({ decision_id: 9 })],
      pileTotal: 214,
    });

    expect(await screen.findByText(/213 older ones are not on this reading/)).toBeTruthy();
  });

  it("says so when the daemon left nothing behind", async () => {
    open({
      rows: [{ row: anchored({ decision_id: 1 }) }],
      pile: [silencing({ decision_id: 9 })],
    });

    expect(await screen.findByText(/All of them are on this reading/)).toBeTruthy();
  });

  /**
   * §5.2 has three verdicts and no fourth. A flag the owner decided is noise leaves through *a
   * meio, e eu sei* with a note; a dismiss button would keep the *não sabia* and make it quiet.
   */
  it("offers the stamp as the way out of a flag, and no dismiss", () => {
    open({
      rows: [{ row: anchored({ decision_id: 1 }), held: held({ judgement: "flagged" }) }],
    });

    const row = within(screen.getByLabelText("Decisions the triager flagged")).getByRole("listitem");
    expect(
      within(row).getByRole("button", { name: /stamp .* as part-way/ }),
    ).toBeTruthy();
    expect(screen.queryByRole("button", { name: /dismiss|ignore|not now/i })).toBeNull();
    expect(screen.getByTitle(/There is no dismiss/)).toBeTruthy();
  });
});
