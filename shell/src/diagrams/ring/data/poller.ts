/**
 * Keeps the raw answers current and publishes the feed: checks every 2.5 s, runs every 5 s, the
 * heavy tree journal only when something moved, tree details only where it did (plus a slow
 * rotation). Does nothing while stopped.
 */
import type { RingData, RingFeed } from "../types";
import { CheckStore, movedUnits, partialTrees, running } from "./checks";
import { compose } from "./compose";
import { Hints } from "./hints";
import { headingsOf, noHeadings, type Headings } from "./names";
import { linkage, runSince, unitKey, LOOSE_AFTER } from "./linkage";
import { Outside } from "./outside";
import { pending } from "./pending";
import { COMPOSE_MAX, COMPOSE_MIN, EVERY, hash, JOURNAL_MAX, JOURNAL_MIN, keyOf, PARALLEL, signature, SOURCE, URGENT } from "./contract";
import type { RingIo, Task } from "./contract";
import type { RawJournalTree, RawRun, RawTree, RawUnit } from "./raw";
import { feedMark, status, type SourceState } from "./status";
import { plainPath } from "./time";

export class RingPoller {
  private timer: ReturnType<typeof setInterval> | null = null;
  private listeners = new Set<() => void>();
  /** Callers of {@link start} that have not stopped yet: the clock runs while there is one. */
  private users = 0;
  private listed: RawJournalTree[] = [];
  private feed: RingFeed | null = null;
  private busy = new Set<string>();
  private sources = new Map<string, SourceState>();

  private due = { queue: 0, runs: 0, history: 0, rotate: 0, specs: 0 };
  private queueUnits: RawUnit[] | null = null;
  private runIds: string[] = [];
  private runInfo = new Map<string, RawRun>();
  /** The tree the run listing puts each running run in, known before the run's detail. */
  private runTree = new Map<string, string>();
  private recheck = new Map<string, number>();
  private trees = new Map<string, RawTree>();
  private journal: RawJournalTree[] | null = null;
  private checks = new CheckStore();
  private openIds: string[] = [];
  private signatures = new Map<string, string>();
  private wantTrees = new Map<string, number>();
  private journalAt = 0;
  private journalFrom = 0;
  private journalDirty = false;
  private journalUrgent = false;
  private rotation = 0;
  private allTreesAt = 0;
  private hints = new Hints();
  private heading: Headings = noHeadings;
  private chased = new Set<string>();
  private outside = new Outside();

  private data: RingData | undefined;
  private text = "";
  private version = "";
  private changed = true;
  private composedAt = 0;

  private readonly io: RingIo;
  private readonly now: () => number;

  constructor(io: RingIo, now: () => number = () => Date.now() / 1000) {
    this.io = io;
    this.now = now;
  }

  subscribe = (listener: () => void) => {
    this.listeners.add(listener);
    return () => void this.listeners.delete(listener);
  };

  getFeed = () => this.feed;

  /** Every row of the last journal read, the finished trees included. */
  journalRows = (): readonly RawJournalTree[] => this.listed;

  /** The project of an open tree whose detail has been read. */
  projectOf = (treeId: string): string | null => this.trees.get(treeId)?.project_id ?? null;

  /** Starts reading; the returned function gives this caller's share up. */
  start(): () => void {
    let held = true;
    const release = () => {
      if (!held) return;
      held = false;
      if (--this.users === 0) this.stop();
    };
    if (this.users++ > 0) return release;
    // Whatever was read before a pause is read again, not passed off as current.
    this.journalAt = Math.min(this.journalAt, this.now() - JOURNAL_MAX);
    this.due.history = 0;
    this.timer = setInterval(() => this.tick(), 100);
    this.tick();
    return release;
  }

  private stop() {
    if (this.timer !== null) clearInterval(this.timer);
    this.timer = null;
  }

  /** A row of the live operations stream: read now what it says moved. */
  nudge(row: { entity_kind: string; id: string }) {
    const soon = this.now();
    if (row.entity_kind === "verify_run") this.due.queue = Math.min(this.due.queue, soon + 0.5);
    else if (row.entity_kind === "run") this.due.runs = Math.min(this.due.runs, soon + 0.5);
    else if (row.entity_kind === "tree_branch" || row.entity_kind === "tree") {
      this.journalDirty = true;
      const id = row.id.split("/")[0];
      if (this.openIds.includes(id)) this.wantTrees.set(id, soon);
    }
  }

  private tick() {
    this.expireHints();
    this.chase();
    this.schedule();
    this.publish();
  }

  private submit(task: Task): boolean {
    const key = keyOf(task);
    if (this.busy.has(key) || this.busy.size >= PARALLEL) return false;
    this.busy.add(key);
    const started = this.now();
    void this.run(task, started).finally(() => this.busy.delete(key));
    return true;
  }

  private async run(task: Task, started: number) {
    const name = SOURCE[task.kind];
    try {
      const at = await this.take(task, started);
      // Spec titles only polish the names: they are no source of the picture.
      if (task.kind !== "specs") this.sources.set(name, { good: at, error: null });
      this.changed = true;
    } catch (error) {
      if (task.kind === "specs") {
        this.due.specs = this.now() + EVERY.history;
        return;
      }
      // A tree only a running agent names may not exist: failing to read it is no fault of the picture.
      const listed = task.kind === "tree" && this.openIds.includes(task.id) && !this.hints.has(task.id);
      if (task.kind !== "tree" || listed)
        this.sources.set(name, { good: this.sources.get(name)?.good ?? null, error: error instanceof Error ? error.message : "failed" });
      const now = this.now();
      if (task.kind === "journal") this.journalAt = now - JOURNAL_MAX + 10;
      else if (task.kind === "tree") {
        if (error instanceof Error && error.message === "HTTP 404" && this.hints.notThere(task.id)) this.drop(task.id);
        if (this.openIds.includes(task.id)) this.wantTrees.set(task.id, now + 5);
      } else if (task.kind === "history") {
        if (task.worktree) this.checks.want(task.worktree);
      } else if (task.kind === "queue" || task.kind === "runs") this.due[task.kind] = now + 2;
    }
  }

  /** Reads and takes in one answer; the result is when it was read. */
  private async take(task: Task, started: number): Promise<number> {
    switch (task.kind) {
      case "queue": {
        const r = await this.io.queue();
        this.takeQueue(r.data);
        return r.at;
      }
      case "runs": {
        const r = await this.io.runs();
        const ids = r.data.filter((x) => x.status === "running").map((x) => String(x.id));
        if (ids.length !== this.runIds.length || ids.some((id) => !this.runIds.includes(id))) this.journalDirty = true;
        this.runIds = ids;
        for (const x of r.data) if (x.tree_job_id) this.runTree.set(String(x.id), x.tree_job_id);
        for (const map of [this.runInfo, this.recheck, this.runTree]) for (const id of map.keys()) if (!ids.includes(id)) map.delete(id);
        return r.at;
      }
      case "run": {
        const again = this.runInfo.has(task.id);
        const r = await this.io.run(task.id, again);
        this.runInfo.set(task.id, r.data);
        const since = runSince(r.data);
        // A run just started may not be linked to its tree yet: look once more.
        if (!again && !r.data.part_of && since !== null && this.now() - since < 2 * LOOSE_AFTER) this.recheck.set(task.id, this.now() + 8);
        return r.at;
      }
      case "journal": {
        const r = await this.io.journal(this.journalUrgent || this.journalDirty ? 0 : JOURNAL_MIN);
        this.takeJournal(r.data, Math.min(started, r.at));
        return r.at;
      }
      case "history": {
        const r = await this.io.history(task.worktree);
        this.checks.take(task.worktree, r.data);
        return r.at;
      }
      case "tree": {
        const r = await this.io.tree(task.id);
        if (!this.openIds.includes(task.id) || r.data.state === "finished") return r.at;
        this.trees.set(task.id, r.data);
        for (const b of Object.values(r.data.manifest.branches)) if (b.worktree) this.checks.wantOnce(b.worktree);
        return r.at;
      }
      case "specs": {
        const r = await this.io.specs();
        this.heading = headingsOf(r.data);
        return r.at;
      }
    }
  }

  private takeQueue(units: RawUnit[]) {
    if (this.queueUnits) {
      const before = running(this.queueUnits);
      const after = running(units);
      const moved = movedUnits(before, after);
      if (moved.length) {
        this.journalDirty = true;
        this.due.history = 0;
        const link = linkage(Object.fromEntries(this.trees));
        for (const unit of moved) {
          const u = before.get(unit) ?? after.get(unit)!;
          const ref = unitKey(u, link);
          if (before.has(unit) && u.worktree) this.checks.want(u.worktree);
          if (ref) this.wantTrees.set(ref[0], 0);
          else if (after.has(unit) && this.now() - this.allTreesAt > 20) {
            this.allTreesAt = this.now();
            for (const id of this.openIds) this.wantTrees.set(id, 0);
          }
        }
      }
    } else this.outside.seed(units, this.now());
    this.queueUnits = units;
  }

  private takeJournal(rows: RawJournalTree[], readFrom: number) {
    this.listed = rows;
    const open = rows.filter((t) => t.state !== "finished");
    for (const t of open) {
      const sig = signature(t);
      if (this.signatures.get(t.id) !== sig) {
        this.wantTrees.set(t.id, 0);
        this.signatures.set(t.id, sig);
      }
    }
    this.journal = open;
    const listed = new Set(rows.map((t) => t.id));
    this.hints.listed(listed);
    this.openIds = [...open.map((t) => t.id), ...this.hints.ids()];
    for (const id of this.trees.keys()) if (!this.openIds.includes(id)) this.trees.delete(id);
    this.journalFrom = readFrom;
    this.prune();
  }

  /** Checks of worktrees no open tree names are not kept, once every tree has been read. */
  private prune() {
    if (this.unread()) return;
    const named = new Set([...this.trees.values()].flatMap((t) => Object.values(t.manifest.branches).map((b) => plainPath(b.worktree))));
    this.checks.keep(named);
  }

  /** Whether a tree that can be read has not been yet. */
  private unread(): boolean {
    return this.openIds.some((id) => !this.trees.has(id) && !this.hints.absent(id));
  }

  private drop(id: string) {
    this.hints.drop(id);
    this.openIds = this.openIds.filter((x) => x !== id);
    this.wantTrees.delete(id);
    this.trees.delete(id);
    this.changed = true;
  }

  private runningRuns(): RawRun[] {
    return this.runIds.flatMap((id) => {
      const r = this.runInfo.get(id);
      return r && r.status === "running" ? [r] : [];
    });
  }

  /** A hint the journal never confirmed is dropped on time, whether or not the journal is read. */
  private expireHints() {
    for (const id of this.hints.expired(this.now())) this.drop(id);
  }

  /** Asks at once for whatever something running cannot be placed without. */
  private chase() {
    if (!this.queueUnits || !this.journal) return;
    const now = this.now();
    const open = pending(this.queueUnits, this.runningRuns(), Object.fromEntries(this.trees), now);
    for (const { runId, treeId, read } of open.runs) {
      const mark = `${runId}/${treeId}/${read}`;
      if (this.chased.has(mark) || this.hints.isGone(treeId)) continue;
      this.chased.add(mark);
      if (!this.openIds.includes(treeId)) {
        this.hints.add(treeId, now);
        this.openIds.push(treeId);
      }
      this.wantTrees.set(treeId, 0);
      this.journalUrgent = true;
    }
    const { changed, stale } = this.outside.settle(open.worktrees, now, this.journalFrom, this.unread());
    if (changed) this.changed = true;
    // Not urgent: a check outside every tree lights nothing, and each journal read is ~9 MB.
    if (stale) this.journalDirty = true;
  }

  private schedule() {
    const now = this.now();
    for (const kind of ["queue", "runs"] as const) {
      if (now >= this.due[kind] && this.submit({ kind })) this.due[kind] = now + EVERY[kind];
    }
    const age = now - this.journalAt;
    if (
      age >= JOURNAL_MAX ||
      (this.journal === null && age >= 3) ||
      (this.journalDirty && age >= JOURNAL_MIN) ||
      (this.journalUrgent && age >= URGENT)
    ) {
      if (this.submit({ kind: "journal" })) {
        this.journalAt = now;
        // `submit` has already started the call, which read the flags.
        this.journalDirty = false;
        this.journalUrgent = false;
      }
    }
    for (const id of this.runIds) if (!this.runInfo.has(id)) this.submit({ kind: "run", id });
    for (const [id, when] of this.recheck) if (now >= when && this.submit({ kind: "run", id })) this.recheck.delete(id);
    for (const [id, notBefore] of this.wantTrees) if (now >= notBefore && this.submit({ kind: "tree", id })) this.wantTrees.delete(id);
    if (this.openIds.length && !this.wantTrees.size && now >= this.due.rotate) {
      this.rotation = (this.rotation + 1) % this.openIds.length;
      this.wantTrees.set(this.openIds[this.rotation], 0);
      this.due.rotate = now + EVERY.rotate;
    }
    if (now >= this.due.history && this.submit({ kind: "history", worktree: null })) this.due.history = now + EVERY.history;
    else if (![...this.busy].some((k) => k.startsWith("history:"))) {
      const worktree = this.checks.next(this.queueUnits);
      if (worktree && this.submit({ kind: "history", worktree })) this.checks.sent(worktree);
    }
    // Last: it takes a slot only when nothing above wants it.
    if (now >= this.due.specs && this.submit({ kind: "specs" })) this.due.specs = now + EVERY.specs;
  }

  private composePicture(now: number) {
    const since = now - this.composedAt;
    if (since < COMPOSE_MIN || (!this.changed && since < COMPOSE_MAX) || !this.journal || !this.queueUnits) return;
    // Never compose "now" out of checks that have stopped being read.
    const good = this.sources.get("checks")?.good;
    if (good == null || now - good > 8) return;
    // The first picture does not wait for a hinted tree, which may never be there to read.
    const coming = this.openIds.some((id) => !this.hints.has(id) && !this.trees.has(id) && (this.wantTrees.has(id) || this.busy.has(`tree:${id}`)));
    if (!this.data && coming && !this.sources.get("tree detail")?.error) return;
    this.composedAt = now;
    this.changed = false;
    const live = new Set(this.queueUnits.map((u) => u.unit));
    const history = this.checks.drawn(live);
    try {
      const data = compose(
        {
          journal: this.journal,
          queue: this.queueUnits,
          trees: Object.fromEntries(this.trees),
          runs: this.runningRuns(),
          outside: this.outside.confirmed,
          partial: partialTrees(this.trees, this.checks, {
            read: this.sources.get(SOURCE.runs)?.good != null,
            ids: this.runIds,
            detailed: this.runInfo,
            treeOf: this.runTree,
          }),
        },
        history,
        now,
        this.heading,
      );
      const text = JSON.stringify(data);
      if (text !== this.text) {
        this.text = text;
        this.version = hash(text);
        this.data = data;
      }
      this.sources.set("picture", { good: now, error: null });
    } catch (error) {
      this.sources.set("picture", { good: this.sources.get("picture")?.good ?? null, error: `cannot be drawn (${(error as Error).name})` });
    }
  }

  private publish() {
    const now = this.now();
    this.composePicture(now);
    if (!this.sources.size) return;
    const next: RingFeed = { v: this.version, ...status(this.sources, this.data !== undefined, now), fixture: false, data: this.data };
    if (this.feed && feedMark(this.feed) === feedMark(next)) return;
    this.feed = next;
    for (const listener of [...this.listeners]) listener();
  }
}
