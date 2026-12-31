// The operation room's chrome, lifted from camadas.html v18: top bar (crumbs, waiting badge and list,
// seq, Pause), explorer on the left, canvas, detail pane on the right, log table at the bottom.
import { useEffect, useRef, useState, type ReactNode } from "react";
import type { StateKey } from "../common/encoding";
import type { OpsTransition } from "../common/opsTypes";
import { formatAge, stageForName, type Token } from "../journey/model";
import { rootStageOf, type PendingItem, type RootModel, type RootNode } from "../root/model";
import { RoomCanvas, type RoomCanvasHandle } from "./RoomCanvas";
import type { EngineHandlers } from "./engine";
import { TONECOL, type SNode, type Scene, type Tone } from "./types";
import "./room.css";

const TONE_OF: Record<StateKey, Tone> = {
  running: "active",
  waiting: "pending",
  red: "danger",
  stuck: "paused",
  done: "done",
  cancelled: "off",
  shadow: "shadow",
  neutral: "off",
};

export type KV = [string, string | number][];

/** One nested row under an explorer token: a tree's branches, each with its own children. */
export interface ExKid {
  id: string;
  name: string;
  tone: Tone;
  /** The path the row opens. */
  go: string[];
  /** Open questions on it, shown as `?n`. */
  wait?: number;
  /** A settled branch is drawn filled. */
  filled?: boolean;
  kids?: ExKid[];
}

export interface RoomProps {
  model: RootModel;
  recent: readonly OpsTransition[];
  seq: number;
  /** Where the room is: `[]`, `[stage]`, `["machine"]`. */
  path: string[];
  /** Names along the path, for the crumbs. */
  names: string[];
  scene: Scene | null;
  /** The detail pane's rows for the layer; the pane lists the waiting items under them. */
  facts: KV;
  paused: boolean;
  onPause: (paused: boolean) => void;
  fire: readonly string[];
  /** A circle was opened (click or zoom). */
  onGo: (go: string[], key: string) => void;
  onUp: () => void;
  onUnfold: () => void;
  onOpenPath: (path: string[]) => void;
  onToken: (token: Token, stage: PendingItem["stage"]) => void;
  onPending: (item: PendingItem) => void;
  /** An answer option on the canvas was clicked: the wait it belongs to. */
  onAnswer: (waitKey: string) => void;
  /** The trees under the Build row, with their branches nested. */
  buildKids?: ExKid[];
  /** Extra top-bar buttons. */
  actions?: ReactNode;
  /** Replaces the canvas (the layers that are lists, not scenes). */
  surface?: ReactNode;
  /** Drawn inside the detail pane under the facts. */
  detail?: ReactNode;
  /** Replaces the detail pane (a node's own panels). */
  pane?: ReactNode;
}

const hhmmss = (iso: string): string => {
  const d = new Date(iso);
  return Number.isNaN(d.getTime()) ? "—" : d.toTimeString().slice(0, 8);
};

const groupOf = (name: string | null): string | null => {
  const id = stageForName(name);
  return id === null ? null : rootStageOf(id);
};

const kv = (rows: KV) => (
  <div className="kv">
    {rows.map(([k, v]) => (
      <span key={k} style={{ display: "contents" }}>
        <span>{k}</span>
        <span>{String(v)}</span>
      </span>
    ))}
  </div>
);

function ExRow({ depth, name, tone, filled, cur, kids, open, onToggle, onClick, extra, wait }: {
  depth: number; name: string; tone: Tone; filled?: boolean; cur: boolean; kids: boolean; open: boolean;
  onToggle: () => void; onClick: () => void; extra?: string | number; wait?: number;
}) {
  return (
    <div className={"er" + (cur ? " cur" : "")} style={{ paddingLeft: 6 + depth * 14 }} onClick={onClick}>
      <span
        className="ch"
        onClick={(ev) => {
          ev.stopPropagation();
          onToggle();
        }}
      >
        {kids ? (open ? "▾" : "▸") : ""}
      </span>
      <span className="sd" style={{ color: TONECOL[tone], background: filled ? TONECOL[tone] : "transparent" }} />
      <span className="nm">{name}</span>
      {wait ? <span className="wq">?{wait}</span> : extra !== undefined ? <span className="ct">{extra}</span> : null}
    </div>
  );
}

export function Room(p: RoomProps) {
  const { model, path } = p;
  const canvas = useRef<RoomCanvasHandle>(null);
  const [hover, setHover] = useState<SNode | null>(null);
  const [open, setOpen] = useState<ReadonlySet<string>>(() => new Set(["build"]));
  const seeded = useRef(false);
  const buildKids = p.buildKids;
  const kidCount = buildKids?.length ?? 0;
  const [listed, setListed] = useState(false);
  // Which side pane is open over the canvas in a narrow window (room.css); wide windows show both.
  const [side, setSide] = useState<"ex" | "dt" | null>(null);
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    const t = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(t);
  }, []);
  useEffect(() => {
    if (!listed) return;
    const close = (ev: MouseEvent) => {
      if (!(ev.target as Element).closest(".wwrap")) setListed(false);
    };
    document.addEventListener("click", close);
    return () => document.removeEventListener("click", close);
  }, [listed]);
  void now;
  // Escape goes up one level, unless an open session pane (or a field) takes it first.
  const up = useRef<() => void>(() => undefined);
  up.current = () => {
    if (p.pane !== undefined || path.length === 0) return;
    canvas.current?.leave("out", path);
    p.onUp();
  };
  useEffect(() => {
    const onKey = (ev: KeyboardEvent) => {
      if (ev.key !== "Escape" || ev.defaultPrevented) return;
      if (ev.target instanceof Element && ev.target.closest("select, input, textarea") !== null) return;
      up.current();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, []);

  // The explorer opens along the path it is on.
  const here0 = path.join("/");
  useEffect(() => {
    if (path.length === 0) return;
    setOpen((prev) => {
      const next = new Set(prev);
      path.forEach((_, i) => next.add(path.slice(0, i + 1).join("/")));
      // A branch can sit under another branch: open the ones above it too.
      const above = (kids: ExKid[] | undefined, trail: string[]): string[] | null => {
        for (const k of kids ?? []) {
          if (k.go.join("/") === here0) return trail;
          const hit = above(k.kids, [...trail, k.go.join("/")]);
          if (hit !== null) return hit;
        }
        return null;
      };
      above(buildKids, [])?.forEach((key) => next.add(key));
      return next.size === prev.size ? prev : next;
    });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [here0, kidCount]);

  // As in the prototype, Build starts open and so does its first tree, once the trees are known.
  const firstKid = p.buildKids?.[0];
  useEffect(() => {
    if (seeded.current || firstKid === undefined) return;
    seeded.current = true;
    setOpen((prev) => new Set(prev).add(firstKid.go.join("/")));
  }, [firstKid]);

  const toggle = (id: string) =>
    setOpen((prev) => {
      const next = new Set(prev);
      if (!next.delete(id)) next.add(id);
      return next;
    });

  const handlers: EngineHandlers = {
    onGo: (go, key) => {
      canvas.current?.leave("in", go, key);
      p.onGo(go, key);
    },
    onUp: () => {
      canvas.current?.leave("out", path);
      p.onUp();
    },
    onUnfold: p.onUnfold,
    onAnswer: ([key]) => p.onAnswer(key),
    onHover: setHover,
  };
  const nav = (to: string[]) => {
    canvas.current?.leave(to.length > path.length ? "in" : "out", to.length > path.length ? to : path);
    p.onOpenPath(to);
  };

  const kidRow = (k: ExKid, depth: number): ReactNode => {
    const key = k.go.join("/");
    return (
      <div key={key}>
        <ExRow depth={depth} name={k.name} tone={k.tone} filled={k.filled} cur={here === key} kids={(k.kids?.length ?? 0) > 0} open={open.has(key)}
          onToggle={() => toggle(key)} onClick={() => nav(k.go)} wait={k.wait} />
        {open.has(key) ? k.kids?.map((c) => kidRow(c, depth + 1)) : null}
      </div>
    );
  };
  const nodes: RootNode[] = [...model.nodes, model.machine];
  const pendingOf = (id: string) => model.pending.filter((x) => x.stage === id).length;
  const here = path.join("/");
  const crumb = (i: number) => path.slice(0, i + 1);
  // The ledger's "where": the circle, then the tree and branch when the row names them.
  const whereOf = (t: OpsTransition): string => {
    const group = groupOf(t.to) ?? groupOf(t.from);
    if (group === null) return "—";
    const label = nodes.find((n) => n.id === group)?.label ?? group;
    if (group !== "build") return label;
    const [treeId, branchName] = t.id.split("/");
    const tree = p.buildKids?.find((k) => k.id === treeId);
    if (tree === undefined) return label;
    const branch = branchName === undefined ? undefined : tree.kids?.find((k) => k.id === branchName);
    return [label, tree.name, ...(branch === undefined ? [] : [branch.name])].join(" / ");
  };

  const pane = p.pane !== undefined ? (
    p.pane
  ) : hover ? (
    <>
      <h4>{hover.go ? "open ›" : hover.unfold ? "click to show all" : "node"}</h4>
      <h3>{hover.title || hover.label || ""}</h3>
      {kv((hover.info ?? []) as KV)}
    </>
  ) : (
    <>
      <h3>{p.names[p.names.length - 1] ?? "nucleos"}</h3>
      {kv(p.facts)}
      {p.detail}
      <h4>Waiting on you</h4>
      {model.pending.filter((x) => path.length === 0 || x.stage === path[0]).map((x) => (
        <div key={`${x.token.kind}:${x.token.id}`} className="er" onClick={() => p.onPending(x)}>
          <span className="sd" style={{ color: TONECOL.pending }} />
          <span className="nm">{x.token.label}</span>
          <span className="ct">{x.token.ageS === null ? "" : formatAge(x.token.ageS)}</span>
        </div>
      ))}
      {model.pending.filter((x) => path.length === 0 || x.stage === path[0]).length === 0 ? <span className="a">—</span> : null}
    </>
  );

  const rows = p.recent
    .filter((t) => path.length === 0 || groupOf(t.to) === path[0] || groupOf(t.from) === path[0])
    .slice(-60)
    .reverse();

  return (
    <div className={"room" + (side === "ex" ? " show-ex" : "") + (side === "dt" || p.pane !== undefined ? " show-dt" : "")}>
      <div className="top">
        <h1 className="sr-only">Operação</h1>
        <button className="btn side" aria-pressed={side === "ex"} onClick={() => setSide(side === "ex" ? null : "ex")}>
          Explorer
        </button>
        <div className="crumbs">
          <a className={"back" + (path.length ? "" : " dis")} title="Back (Esc)" onClick={() => nav(path.slice(0, -1))}>
            ‹
          </a>
          <a className={path.length ? "" : "cur"} onClick={() => nav([])}>
            nucleos
          </a>
          {p.names.map((n, i) => (
            <span key={i} style={{ display: "contents" }}>
              <span className="sl">/</span>
              <a className={i === p.names.length - 1 ? "cur" : ""} onClick={() => nav(crumb(i))}>
                {n}
              </a>
            </span>
          ))}
        </div>
        <span className="sp" />
        <span className="wwrap">
          <button className="btn wbtn" title="Everything waiting on you — click to list" onClick={() => setListed((v) => !v)}>
            <span className={"badge" + (model.pending.length ? " ask" : "")}>{model.pending.length}</span>
          </button>
          <div className={"wlist" + (listed ? " on" : "")}>
            {model.pending.map((x) => (
              <div
                key={`${x.token.kind}:${x.token.id}`}
                className="er"
                title={x.token.label}
                onClick={() => {
                  setListed(false);
                  p.onPending(x);
                }}
              >
                <span className="sd" style={{ color: TONECOL.pending }} />
                <span className="nm">{x.token.label}</span>
                <span className="ct">{x.token.ageS === null ? "" : formatAge(x.token.ageS)}</span>
              </div>
            ))}
            {model.pending.length === 0 ? <span className="a">—</span> : null}
          </div>
        </span>
        <span className={"live" + (p.paused ? " paused" : "")}>
          <span className="dot" />
          <span>seq {p.seq}</span>
        </span>
        <button className="btn" onClick={() => p.onPause(!p.paused)}>
          {p.paused ? "Resume" : "Pause"}
        </button>
        {p.actions}
        <button className="btn side" aria-pressed={side === "dt"} onClick={() => setSide(side === "dt" ? null : "dt")}>
          Details
        </button>
      </div>
      <nav className="ex" aria-label="Explorer" data-own>
        <div className={"er" + (path.length ? "" : " cur")} onClick={() => nav([])}>
          <span className="ch" />
          <span className="sd" style={{ color: "var(--text)" }} />
          <span className="nm">nucleos</span>
        </div>
        {nodes.map((n) => {
          const expanded = open.has(n.id);
          const tone: Tone = n.id === "master" ? (model.verdict === "red" ? "danger" : model.verdict === "green" ? "good" : "off") : n.count ? "active" : "off";
          return (
            <div key={n.id}>
              <ExRow depth={1} name={n.label} tone={tone} filled={n.id === "master" && model.verdict === "green"} cur={here === n.id} kids={(n.id === "build" && p.buildKids !== undefined ? p.buildKids.length : n.tokens.length) > 0} open={expanded}
                onToggle={() => toggle(n.id)} onClick={() => nav([n.id])} extra={n.id === "master" ? model.verdict : n.count} wait={pendingOf(n.id)} />
              {expanded
                ? n.id === "build" && p.buildKids !== undefined
                  ? p.buildKids.map((k) => kidRow(k, 2))
                  : n.tokens.map((t) => (
                      <ExRow key={`${t.kind}:${t.id}`} depth={2} name={t.label} tone={TONE_OF[t.state]} cur={false} kids={false} open={false}
                        onToggle={() => undefined} onClick={() => p.onToken(t, n.id)} wait={t.state === "waiting" ? 1 : 0} />
                    ))
                : null}
            </div>
          );
        })}
      </nav>
      {p.surface !== undefined ? (
        <div className="cv" style={{ overflow: "auto", padding: 16 }}>
          {p.surface}
        </div>
      ) : (
        <RoomCanvas ref={canvas} scene={p.scene} levelKey={here} depth={path.length} paused={p.paused} fire={p.fire} handlers={handlers} />
      )}
      <aside className="dt" data-own>
        {pane}
      </aside>
      <div className="log" data-own>
        <div className="r hdr">
          <span>seq</span>
          <span>time</span>
          <span>where</span>
          <span>what</span>
          <span>cause</span>
          <span>anchor</span>
        </div>
        {rows.map((t) => (
          <div key={t.seq} className="r">
            <span className="f">{t.seq}</span>
            <span>{hhmmss(t.at)}</span>
            <span title={whereOf(t)}>{whereOf(t)}</span>
            <span title={`${t.entity_kind} ${t.id} · ${t.from ?? "—"} → ${t.to}`}>
              {t.entity_kind} {t.id} · {t.from ?? "—"} → {t.to}
            </span>
            <span title={t.cause ?? undefined}>{t.cause ?? ""}</span>
            <span className="f">{t.run_id ?? ""}</span>
          </div>
        ))}
      </div>
    </div>
  );
}
