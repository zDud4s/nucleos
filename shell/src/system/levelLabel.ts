const SHORT: Record<string, string> = {
  "read-only": "Read",
  "run-creating": "Runs",
  admin: "Admin",
  owner: "Owner",
};

/** The short word a level badge shows; the full level goes in the badge's `title`. */
export function levelWord(level: string): string {
  return SHORT[level] ?? level;
}
