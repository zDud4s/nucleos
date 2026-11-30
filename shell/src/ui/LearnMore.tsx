import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { docsAvailable, docsKnown, docsUrl } from "../app/docs-link";
import { inTauri } from "../app/desktop-toast";
import { resolveTheme } from "../app/theme";

export interface LearnMoreProps {
  /** The docs page, like `use/remote-access/`. */
  page: string;
}

/**
 * A "Learn more" door to the bundled documentation. Nothing renders until the docs are known to be
 * bundled. A browser opens a new tab; the desktop shell asks Rust for a dedicated docs window,
 * because the docs can never be framed and must not replace the main window.
 */
export function LearnMore({ page }: LearnMoreProps) {
  // Seeded from the cache so a settled probe renders the link on the first pass.
  const [available, setAvailable] = useState(() => docsKnown() === true);
  useEffect(() => {
    let live = true;
    void docsAvailable().then((ok) => {
      if (live) setAvailable(ok);
    });
    return () => {
      live = false;
    };
  }, []);
  if (!available) return null;

  const url = docsUrl(page, resolveTheme());
  if (!inTauri()) {
    return (
      <a
        className="ui-button ui-button-link ui-learn-more"
        href={url} target="_blank" rel="noopener noreferrer">
        Learn more
      </a>
    );
  }
  return (
    <button
      type="button"
      className="ui-button ui-button-link ui-learn-more"
      onClick={() => {
        void invoke("open_docs", { url }).catch(() => undefined);
      }}
    >
      Learn more
    </button>
  );
}
