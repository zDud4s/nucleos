/** Trees only a running agent names: asked for a while, and left alone once they are not there. */
import { GIVE_UP } from "./contract";

/** How long a hint the journal never confirms is followed, seconds. */
const HINT = 90;

export class Hints {
  private until = new Map<string, number>();
  private refused = new Map<string, number>();
  private gone = new Set<string>();

  add(id: string, now: number) {
    this.until.set(id, now + HINT);
  }

  has = (id: string) => this.until.has(id);
  ids = () => [...this.until.keys()];
  isGone = (id: string) => this.gone.has(id);
  /** A hinted tree that answered 404 holds nothing back. */
  absent = (id: string) => this.until.has(id) && this.refused.has(id);
  expired = (now: number) => this.ids().filter((id) => this.until.get(id)! <= now);

  drop(id: string) {
    this.until.delete(id);
  }

  /** Counts a 404; true once the tree is not to be asked for again. */
  notThere(id: string): boolean {
    if (!this.until.has(id)) return false;
    const times = (this.refused.get(id) ?? 0) + 1;
    this.refused.set(id, times);
    if (times < GIVE_UP) return false;
    this.gone.add(id);
    return true;
  }

  /** The journal lists these: they are real trees now. */
  listed(ids: ReadonlySet<string>) {
    for (const id of ids) {
      this.until.delete(id);
      this.gone.delete(id);
      this.refused.delete(id);
    }
  }
}
