/** An access level as the shell writes it: `run-creating` reads "Run-creating". */
export function levelName(level: string): string {
  return level.charAt(0).toUpperCase() + level.slice(1);
}
