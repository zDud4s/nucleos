import { useState } from "react";
import ReactDOM from "react-dom/client";
import { Button } from "../ui/Button";
import { Modal } from "../ui/Modal";
import { applyUpdate, useUpdateReady } from "./sw-register";
import "./update-bar.css";

/** A composer with text in it: the chats textarea is the only place a draft lives. */
export function composerHasDraft(doc: Document = document): boolean {
  return Array.from(doc.querySelectorAll<HTMLTextAreaElement>("textarea.chats-composer-text")).some(
    (field) => field.value.trim() !== "",
  );
}

/**
 * The single "Atualizar" button, shown only when a newer build is waiting. It never reloads by
 * itself; with a draft in the composer the tap first asks to discard it.
 */
export function UpdateButton({ hasDraft = composerHasDraft }: { hasDraft?: () => boolean }) {
  const ready = useUpdateReady();
  const [confirming, setConfirming] = useState(false);
  if (!ready) return null;

  return (
    <>
      <Button variant="primary" onClick={() => (hasDraft() ? setConfirming(true) : applyUpdate())}>
        Atualizar
      </Button>
      <Modal
        open={confirming}
        onOpenChange={setConfirming}
        title="Descartar o rascunho?"
        footer={
          <>
            <Button onClick={() => setConfirming(false)}>Cancelar</Button>
            <Button
              variant="primary"
              onClick={() => {
                setConfirming(false);
                applyUpdate();
              }}
            >
              Atualizar
            </Button>
          </>
        }
      />
    </>
  );
}

export function UpdateBar() {
  const ready = useUpdateReady();
  if (!ready) return null;
  return (
    <div className="update-bar">
      <UpdateButton />
    </div>
  );
}

/** Mount the bar in its own React root, beside the app's, so no app file has to know about it. */
export function mountUpdateBar(): void {
  const host = document.createElement("div");
  host.id = "update-bar-root";
  document.body.appendChild(host);
  ReactDOM.createRoot(host).render(<UpdateBar />);
}
