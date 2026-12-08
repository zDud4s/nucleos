import { describe, expect, it } from "vitest";
import { MESSAGE_SENTENCES } from "./Chats";

// The relay refuses a turn that came in from a messaging channel with the channel-neutral
// `remote_origin` (the v1 per-app refusal is gone, see legacy-telegram.guard.test.ts).
describe("relay refusal sentences", () => {
  it("explains remote_origin in words, not the bare code", () => {
    const sentence = MESSAGE_SENTENCES["remote_origin"];
    expect(sentence).toBeDefined();
    expect(sentence).toContain("messaging channel");
    expect(sentence).not.toMatch(/telegram/i);
  });

  it("names no single messaging app in any refusal", () => {
    for (const sentence of Object.values(MESSAGE_SENTENCES)) {
      expect(sentence).not.toMatch(/telegram/i);
    }
  });
});
