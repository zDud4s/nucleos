import { useEffect, useState, type ReactNode } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { apiText, isApiRefusal, isApiUnavailable } from "../data/client";
import { getTransport } from "../data/transport";
import { DAEMON_NAME } from "../copy";
import { keys } from "../data/keys";
import { POLL, backgroundCadence } from "../data/poll";
import { useHealth } from "../data/system";
import { LogoMark } from "../ui";
import { checkTowerLink } from "../remote/connection";
import { isRemote } from "../remote/host";

/**
 * The handshake, as a reading.
 *
 * `connecting` is deliberately not one of the two takeovers: it is what the
 * shell knows before the first probe answers, and it is neither an outage nor a
 * refusal.
 */
type Handshake = "connecting" | "unreachable" | "unauthorised" | "through";

/**
 * Did the núcleo answer, and refuse us?
 *
 * `ApiUnavailable{kind:"token"}` belongs here rather than with the outages: a locked or empty
 * keychain is not the daemon being down, and "wait" would be advice that never comes true.
 */
function notAuthorised(error: unknown): boolean {
  if (isApiUnavailable(error)) return error.kind === "token";
  if (isApiRefusal(error)) return error.status === 401 || error.status === 403;
  return false;
}

function unreachable(error: unknown): boolean {
  return isApiUnavailable(error) && error.kind === "transport";
}

/** How many failed probes in a row the remote build needs before it takes the screen. */
export const REMOTE_FAILURES = 3;

export interface ConnectionGateProps {
  children: ReactNode;
}

/**
 * Nothing renders until the núcleo has answered, and *how* it failed to answer
 * decides which page you get.
 *
 * Two full-page takeovers, never one. They look similar and they mean opposite
 * things:
 *
 * - **unreachable** — there was no answer. Waiting is the entire treatment; the shell keeps asking
 *   and lets itself back in the moment the daemon is up.
 * - **not authorised** — there *was* an answer, and it was no. The daemon token rotates on daemon
 *   restart, so a window holding the old one is refused for as long as it stays open; "retrying…"
 *   would be a lie.
 *
 * Collapsing the two into one screen is the failure this component exists to prevent. Anything else
 * the daemon does (a 500 on `/status`, a missing route) renders the shell: many pages do not need
 * `/status`, and a takeover for one bad route would take the whole window away.
 *
 * The remote build reaches the daemon over a phone's network, where one lost probe is ordinary:
 * once the shell is up it stays up and `TowerBanner` reports the outage, and before that it takes
 * {@link REMOTE_FAILURES} failures in a row to say unreachable.
 */
export function ConnectionGate({ children }: ConnectionGateProps) {
  const health = useHealth();

  /**
   * The first *authenticated* call, and therefore the proof that the credential still works.
   * `/health` is unauthenticated by design, so stopping at it would show a full UI to a window
   * whose token had rotated. Kept polling, so a window back from the tray finds out immediately.
   */
  const status = useQuery({
    queryKey: keys.status,
    queryFn: () => apiText("/status"),
    refetchInterval: backgroundCadence(POLL.fast),
    refetchIntervalInBackground: true,
    enabled: health.data === true,
  });

  const measured = read(health.data, status.error);

  const remote = isRemote();
  const queryClient = useQueryClient();
  const [connected, setConnected] = useState(false);
  const [failures, setFailures] = useState(0);
  const failing = measured === "unreachable";
  // One stamp per failed answer, whichever of the two probes gave it.
  const stamp = health.data === false ? health.dataUpdatedAt : status.errorUpdatedAt;

  useEffect(() => {
    if (measured === "through") setConnected(true);
  }, [measured]);

  useEffect(() => {
    if (!failing) setFailures(0);
    else setFailures((count) => count + 1);
  }, [failing, stamp]);

  // The banner only knows what its own probe found, so ask it to look.
  useEffect(() => {
    if (remote && connected && failing) void checkTowerLink(queryClient);
  }, [remote, connected, failing, queryClient]);

  let reading = measured;
  if (remote && failing) {
    if (connected) reading = "through";
    else if (failures < REMOTE_FAILURES) reading = "connecting";
  }

  if (reading === "connecting") {
    return (
      <div className="app-takeover app-takeover-quiet">
        <div className="app-takeover-card">
          <LogoMark mode="boot" size={112} label={`reaching the ${DAEMON_NAME}`} />
        </div>
      </div>
    );
  }

  if (reading === "unreachable") {
    return (
      <div className="app-takeover" role="alert">
        <div className="app-takeover-card">
          <h1 className="app-takeover-title">daemon unreachable</h1>
          <p className="app-takeover-body">
            The {DAEMON_NAME} is not responding on {getTransport().label}. Nothing here is lost. The shell keeps asking, and
            this window comes back on its own the moment the daemon does.
          </p>
          <p className="app-takeover-hint">retrying every {POLL.fast / 1000} seconds</p>
        </div>
      </div>
    );
  }

  if (reading === "unauthorised") {
    return (
      <div className="app-takeover" role="alert">
        <div className="app-takeover-card">
          <h1 className="app-takeover-title">reachable, not authorised</h1>
          <p className="app-takeover-body">
            The {DAEMON_NAME} replied and refused this window's credential. The daemon token is rotated when the
            daemon restarts, and this window is still holding the one it read at startup.
          </p>
          <p className="app-takeover-hint">
            Waiting will not clear this. Restart NucleOS so the shell reads the current token.
          </p>
        </div>
      </div>
    );
  }

  return <>{children}</>;
}

/**
 * The order of these tests is the whole logic.
 *
 * A dead daemon outranks a stale credential: a token error left over from the last round is about
 * a moment that has passed, and reporting it would send someone to restart an app when the real
 * problem is a process that is not running.
 */
function read(healthy: boolean | undefined, statusError: unknown): Handshake {
  if (healthy === false) return "unreachable";
  if (healthy === undefined) return "connecting";
  if (notAuthorised(statusError)) return "unauthorised";
  if (unreachable(statusError)) return "unreachable";
  return "through";
}
