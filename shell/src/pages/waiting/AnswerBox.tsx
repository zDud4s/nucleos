import { useEffect, useRef, useState, type ReactNode } from "react";
import { Button, Kbd } from "../../ui";
import "./waiting-actions.css";

export interface AnswerBoxProps {
  onSend: (text: string) => void;
  onCancel: () => void;
}

/** The owner's own words. Ctrl/Cmd+Enter sends, Esc cancels; both are the box's, because typing mutes the page's keys. */
export function AnswerBox({ onSend, onCancel }: AnswerBoxProps): ReactNode {
  const [text, setText] = useState("");
  const box = useRef<HTMLTextAreaElement | null>(null);
  useEffect(() => box.current?.focus(), []);
  const send = () => {
    if (text.trim() !== "") onSend(text.trim());
  };
  return (
    <div className="wp-answer">
      <textarea
        ref={box}
        value={text}
        onChange={(e) => setText(e.target.value)}
        onKeyDown={(e) => {
          if (e.key === "Enter" && (e.ctrlKey || e.metaKey)) {
            e.preventDefault();
            send();
          } else if (e.key === "Escape") {
            e.preventDefault();
            onCancel();
          }
        }}
        placeholder="Your answer"
        aria-label="Your answer"
      />
      <div className="wp-answer-actions">
        <Button variant="primary" disabled={text.trim() === ""} onClick={send}>
          Send <Kbd>Ctrl Enter</Kbd>
        </Button>
        <Button variant="quiet" onClick={onCancel}>
          Cancel <Kbd>Esc</Kbd>
        </Button>
      </div>
    </div>
  );
}
