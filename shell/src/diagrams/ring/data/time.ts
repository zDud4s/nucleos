/** Epoch seconds of an RFC 3339 stamp, to the microsecond, or `null`. */
export function ts(s: string | null | undefined): number | null {
  if (!s) return null;
  const m = /^(.*?\d{2}:\d{2}:\d{2})(?:\.(\d+))?(.*)$/.exec(s);
  if (!m) return null;
  const whole = Date.parse(m[1] + m[3]);
  if (Number.isNaN(whole)) return null;
  const micro = Number((m[2] ?? "").slice(0, 6).padEnd(6, "0"));
  return (whole * 1000 + micro) / 1e6;
}

export function plainPath(p: string | null | undefined): string {
  return (p ?? "").replace(/\\\\\?\\/g, "").replace(/\\/g, "/").replace(/\/+$/, "").toLowerCase();
}
