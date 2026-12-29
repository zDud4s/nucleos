/**
 * Keeps the runs, the projects, the run details and the live fleet current beside the ring's poller,
 * and publishes the living feed. Does nothing while stopped, and never has two reads of one kind out.
 */
import type { FleetNode, FleetEvent } from "../../../fleet/types";
import type { RawJournalTree } from "../../ring/data/raw";
import type { RingFeed, RingSource } from "../../ring/types";
import type { LivingData, LivingFeed } from "../types";
import { compose, firstLook } from "./compose";
import { RECENT } from "./history";
import type { LivingIo } from "./io";
import { agentName, PAUSED, stamp } from "./names";
import type { LivingRunRow, RunFacts } from "./raw";

/** What is taken from the ring's poller. */
export interface RingSide {
  getFeed(): RingFeed | null;
  subscribe(listener: () => void): () => void;
  journalRows(): readonly RawJournalTree[];
  projectOf(treeId: string): string | null;
}

const EVERY = { runs: 3, projects: 60 };
/** Run and tree details asked in one turn. */
const BUDGET = 4;

const tenth = (x: number) => Math.round(x * 10) / 10;
const reason = (error: unknown) => (error instanceof Error ? error.message : "failed");

export class LivingPoller {
  private timer: ReturnType<typeof setInterval> | null = null;
  private release: (() => void)[] = [];
  private listeners = new Set<() => void>();
  private users = 0;
  private busy = new Set<"projects" | "runs" | "details">();
  private due = { projects: 0, runs: 0 };

  private rows: LivingRunRow[] = [];
  private runsAt: number | null = null;
  private runsError: string | null = null;
  private projects: string[] | null = null;
  private fleet = new Map<string, FleetNode>();
  private fleetAt: number | null = null;
  private fleetError: string | null = null;
  private details = new Map<string, RunFacts>();
  private treeProject = new Map<string, string>();

  private data: LivingData | undefined;
  private text = "";
  private version = 0;
  private mark = "";
  private feed: LivingFeed;

  private readonly io: LivingIo;
  private readonly ring: RingSide;
  private readonly now: () => number;

  constructor(io: LivingIo, ring: RingSide, now: () => number = () => Date.now() / 1000) {
    this.io = io;
    this.ring = ring;
    this.now = now;
    this.feed = { now: now(), age: null, down: false, sources: {} };
  }

  subscribe = (listener: () => void) => {
    this.listeners.add(listener);
    return () => void this.listeners.delete(listener);
  };

  getFeed = () => this.feed;

  /** Starts reading; the returned function gives this caller's share up. The ring's poller has its own. */
  start(): () => void {
    let held = true;
    const release = () => {
      if (!held) return;
      held = false;
      if (--this.users === 0) this.stop();
    };
    if (this.users++ > 0) return release;
    this.release = [
      this.ring.subscribe(() => this.publish()),
      this.io.fleet({
        onEvent: (event) => this.takeFleet(event),
        onError: (error) => {
          this.fleetError = error;
          this.publish();
        },
      }),
    ];
    this.timer = setInterval(() => this.tick(), 1000);
    this.tick();
    return release;
  }

  private stop() {
    if (this.timer !== null) clearInterval(this.timer);
    this.timer = null;
    for (const release of this.release) release();
    this.release = [];
  }

  private tick() {
    const now = this.now();
    if (now >= this.due.projects) void this.once("projects", () => this.readProjects());
    if (now >= this.due.runs) void this.once("runs", () => this.readRuns());
    void this.once("details", () => this.lookUp());
    this.publish();
  }

  private async once(kind: "projects" | "runs" | "details", read: () => Promise<void>) {
    if (this.busy.has(kind)) return;
    this.busy.add(kind);
    try {
      await read();
    } finally {
      this.busy.delete(kind);
    }
  }

  private async readProjects() {
    const started = this.now();
    try {
      this.projects = await this.io.projects();
      this.due.projects = started + EVERY.projects;
      this.publish();
    } catch {
      this.due.projects = started + EVERY.runs;
    }
  }

  private async readRuns() {
    this.due.runs = this.now() + EVERY.runs;
    try {
      this.rows = await this.io.runs();
      this.runsAt = this.now();
      this.runsError = null;
      for (const r of this.rows) if (r.tree_job_id && r.project_id) this.treeProject.set(r.tree_job_id, String(r.project_id));
    } catch (error) {
      this.runsError = reason(error);
    }
    this.publish();
  }

  /** A few detail reads per turn, each asked once: what an unnamed run is, and whose a finished tree is. */
  private async lookUp() {
    const rows = this.rows;
    const prompts = new Map(rows.map((r) => [String(r.id), r.prompt_excerpt ?? null]));
    const asked: Promise<void>[] = [];
    for (const r of rows) {
      if (asked.length === BUDGET || this.timer === null) break;
      const id = String(r.id);
      if (this.details.has(id) || r.chat_title) continue;
      const paused = (r.prompt_excerpt ?? "").startsWith(PAUSED);
      const recent = this.now() - (stamp(r.completed_at) ?? 0) < RECENT;
      if (r.status !== "running" && !(paused && recent)) continue;
      asked.push(this.readRun(id, prompts));
    }
    const unowned = this.ring
      .journalRows()
      .filter((t) => t.state === "finished" && !this.treeProject.has(t.id))
      .sort((a, b) => (b.created_at ?? "").localeCompare(a.created_at ?? ""))
      .slice(0, BUDGET - asked.length);
    if (this.timer !== null) asked.push(...unowned.map((t) => this.readOwner(t.id)));
    await Promise.all(asked);
  }

  private async readRun(id: string, prompts: ReadonlyMap<string, string | null>) {
    try {
      const d = await this.io.run(id);
      const head = d.lineage?.[0];
      const first = head && String(head.id) !== id ? String(head.id) : null;
      // The detail of a run carries no prompt: only the listing can say how the first one opened.
      this.details.set(id, { partOf: d.part_of, resumed: first !== null, first: first === null ? null : (prompts.get(first) ?? null) });
      this.publish();
    } catch {
      // Asked again on a later turn.
    }
  }

  private async readOwner(treeId: string) {
    try {
      this.treeProject.set(treeId, String((await this.io.tree(treeId)).project_id ?? ""));
      this.publish();
    } catch (error) {
      // A tree that is gone stays gone; any other failure is asked again on a later turn.
      if (reason(error) === "HTTP 404") this.treeProject.set(treeId, "");
    }
  }

  private takeFleet(event: FleetEvent) {
    if (event.t === "snapshot") this.fleet = new Map(event.nodes.map((n) => [n.id, n]));
    else if (event.t === "node") this.fleet.set(event.node.id, event.node);
    else if (event.t === "removed") {
      for (const [id, n] of this.fleet) if (id === event.node_id || n.root_id === event.node_id) this.fleet.delete(id);
    }
    this.fleetAt = this.now();
    this.fleetError = null;
    // Lines and metrics arrive many times a second and draw nothing here: the clock picks up the rest.
    if (event.t === "snapshot" || event.t === "node" || event.t === "removed") this.publish();
  }

  private projectOf = (treeId: string): string | null => {
    if (!this.treeProject.has(treeId)) {
      const project = this.ring.projectOf(treeId);
      if (project) this.treeProject.set(treeId, String(project));
    }
    return this.treeProject.get(treeId) || null;
  };

  private picture(now: number): LivingData | undefined {
    if (!this.projects) return undefined;
    const ring = this.ring.getFeed()?.data;
    const name = (r: LivingRunRow) => agentName(r, this.details.get(String(r.id)));
    if (!ring || this.runsAt === null) return firstLook(this.rows, this.projects, name);
    return compose({
      ring,
      rows: this.rows,
      journal: this.ring.journalRows(),
      projects: this.projects,
      fleet: [...this.fleet.values()],
      projectOf: this.projectOf,
      name,
      now,
    });
  }

  private publish() {
    if (this.timer === null) return;
    const now = this.now();
    const ring = this.ring.getFeed();
    const sources: Record<string, RingSource> = {};
    for (const [name, source] of Object.entries(ring?.sources ?? {})) if (source.error) sources[name] = source;
    const since = (at: number | null) => (at === null ? null : tenth(now - at));
    if (this.runsError) sources.runs = { age: since(this.runsAt), error: this.runsError };
    if (this.fleetError) sources.sessions = { age: since(this.fleetAt), error: this.fleetError };
    const age =
      ring?.age != null && this.runsAt !== null ? tenth(Math.max(ring.age, now - this.runsAt - EVERY.runs - 1, 0)) : null;
    const down = ring?.down ?? false;

    const data = this.picture(now);
    const text = data ? JSON.stringify(data) : "";
    if (text !== this.text) {
      this.text = text;
      this.data = data;
      this.version++;
    }
    const mark = JSON.stringify([
      this.version,
      down,
      age === null ? null : Math.floor(age),
      Object.entries(sources).map(([k, s]) => [k, s.error]),
    ]);
    if (mark === this.mark) return;
    this.mark = mark;
    this.feed = { now, age, down, sources, data: this.data };
    for (const listener of [...this.listeners]) listener();
  }
}
