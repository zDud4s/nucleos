import { useThemes } from "../data/themes";
import { SheetButton } from "../ui";
import { ThemesAccepted } from "./ThemesAccepted";
import { ThemesProposed } from "./ThemesProposed";
import "./ThemesProposed.css";

/**
 * One compact "Themes" block: a button with the counts. It opens a side sheet that lists the proposed themes and then the accepted ones, one row each. Rows mount only while
 * the sheet is open, so a closed block costs no per-theme fetch. Nothing renders when there are no themes.
 */
export function Themes() {
  const proposed = useThemes("proposed");
  const accepted = useThemes("accepted");
  const np = proposed.data?.length ?? 0;
  const na = accepted.data?.length ?? 0;
  if (np + na === 0 && !proposed.isError) return null;
  const summary = np > 0 ? `Themes ${na} · ${np} proposed` : `Themes ${na}`;
  return (
    <section className="themes-block" aria-label="Themes">
      <SheetButton label={summary} title="Themes">
        <ThemesProposed />
        <ThemesAccepted />
      </SheetButton>
    </section>
  );
}
