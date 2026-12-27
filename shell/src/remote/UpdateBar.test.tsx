(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act } from "react";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";

const applyUpdate = vi.fn();
let ready = true;
vi.mock("./sw-register", () => ({
  applyUpdate: () => applyUpdate(),
  useUpdateReady: () => ready,
}));

let phone = false;
vi.mock("../lib/useIsPhone", () => ({ useIsPhone: () => phone }));

import { clearDraft, saveDraft } from "../chats/drafts";
import { UpdateBar, UpdateButton, composerHasDraft, hasDraftAnywhere } from "./UpdateBar";

beforeEach(() => {
  ready = true;
  applyUpdate.mockClear();
});
afterEach(() => cleanup());

describe("UpdateButton", () => {
  it("renders nothing until an update is ready", () => {
    ready = false;
    render(<UpdateButton hasDraft={() => false} />);
    expect(screen.queryByRole("button", { name: "Atualizar" })).toBeNull();
  });

  it("applies the update on tap when there is no draft", () => {
    render(<UpdateButton hasDraft={() => false} />);
    fireEvent.click(screen.getByRole("button", { name: "Atualizar" }));
    expect(applyUpdate).toHaveBeenCalledTimes(1);
  });

  it("asks before discarding a draft, and Cancelar leaves everything as it was", () => {
    render(<UpdateButton hasDraft={() => true} />);
    fireEvent.click(screen.getByRole("button", { name: "Atualizar" }));
    expect(applyUpdate).not.toHaveBeenCalled();
    expect(screen.getByText("Descartar o rascunho?")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Cancelar" }));
    expect(applyUpdate).not.toHaveBeenCalled();
  });

  it("applies the update once the draft discard is confirmed", () => {
    render(<UpdateButton hasDraft={() => true} />);
    fireEvent.click(screen.getByRole("button", { name: "Atualizar" }));
    const buttons = screen.getAllByRole("button", { name: "Atualizar" });
    act(() => {
      fireEvent.click(buttons[buttons.length - 1] as HTMLElement);
    });
    expect(applyUpdate).toHaveBeenCalledTimes(1);
  });
});

describe("composerHasDraft", () => {
  afterEach(() => {
    document.body.innerHTML = "";
  });

  it("is false with an empty or blank composer, true with text", () => {
    document.body.innerHTML = '<textarea class="chats-composer-text"></textarea>';
    const field = document.querySelector("textarea") as HTMLTextAreaElement;
    expect(composerHasDraft()).toBe(false);
    field.value = "   ";
    expect(composerHasDraft()).toBe(false);
    field.value = "olá";
    expect(composerHasDraft()).toBe(true);
  });

  it("ignores other textareas", () => {
    document.body.innerHTML = "<textarea>notes</textarea>";
    (document.querySelector("textarea") as HTMLTextAreaElement).value = "notes";
    expect(composerHasDraft()).toBe(false);
  });
});

describe("UpdateBar", () => {
  it("floats on a wide screen and not on a phone", () => {
    phone = false;
    render(<UpdateBar />);
    expect(screen.getByRole("button", { name: "Atualizar" })).toBeTruthy();
    cleanup();
    phone = true;
    render(<UpdateBar />);
    expect(screen.queryByRole("button", { name: "Atualizar" })).toBeNull();
  });
});

describe("hasDraftAnywhere", () => {
  it("counts a draft kept for a conversation that is not on screen", () => {
    expect(hasDraftAnywhere()).toBe(false);
    saveDraft("c1", { text: "meio escrito", images: [] });
    expect(hasDraftAnywhere()).toBe(true);
    clearDraft("c1");
    expect(hasDraftAnywhere()).toBe(false);
  });
});
