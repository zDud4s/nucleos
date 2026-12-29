// Kept apart from System.tsx so the router can validate without importing the lazy page.

/** A channel id, the grammar: a lowercase letter, then up to 31 of `[a-z0-9-]`. */
const CHANNEL_ID = /^[a-z][a-z0-9-]{0,31}$/;

/** A settings section or document name: `brain`, `keep_awake`, `channels/telegram`. */
const SECTION = /^[a-z][a-z0-9_-]{0,31}(\/[a-z0-9_-]{1,32})?$/;

/**
 * The search params `/system/$view` understands: `channel` on the notifications tab, `section` on settings.
 *
 * Anything that is not well formed (empty, wrong type, odd characters) is dropped, so
 * the page falls back to the Default scope instead of asking the daemon for a malformed channel.
 */
export function validateSystemSearch(search: Record<string, unknown>): { channel?: string; section?: string } {
  const { channel, section } = search;
  return {
    ...(typeof channel === "string" && CHANNEL_ID.test(channel) ? { channel } : {}),
    ...(typeof section === "string" && SECTION.test(section) ? { section } : {}),
  };
}
