import { Button, Tip } from "../ui";
import { useTowerLink } from "./connection";

const CAUSE: Record<"offline" | "unreachable", string> = {
  offline: "This device has no network. Check Wi-Fi or mobile data.",
  unreachable: "The tower is not responding. Check that Tailscale is on and the tower is running.",
};

/** The flag for a tower that does not answer. Nothing at all while the link is not down. */
export function TowerBanner() {
  const { state, cause, busy, retry } = useTowerLink();
  if (state !== "down") return null;
  return (
    <div className="tower-banner" role="status">
      <Tip tip={CAUSE[cause ?? "unreachable"]}>
        <span className="tower-banner-label">Sem ligação à torre</span>
      </Tip>
      <Button onClick={retry} disabled={busy}>
        Tentar de novo
      </Button>
    </div>
  );
}
