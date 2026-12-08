import { Link } from "@tanstack/react-router";
import { CopyButton, ErrorNote, PageHeader } from "../ui";

export interface RouteErrorProps {
  /**
   * Whatever the page threw.
   *
   * `unknown` and not `Error`: a `throw` or rejection may carry anything, and a thrown string must
   * not crash the crash screen. Typed structurally so the component renders on its own in its test.
   */
  error: unknown;
  /**
   * The router's offer to re-render the boundary's subtree.
   *
   * Declared because the router passes it, deliberately not used: re-rendering the same page
   * against the same daemon answer throws the same error, so a "Try again" would do nothing
   * visible. The two ways out are the ones below: leave, or take the report to somebody.
   */
  reset?: () => void;
}

/**
 * A route that threw, drawn inside the shell rather than instead of it.
 *
 * React unmounts the whole tree under an uncaught throw, which would take the rail, the connection
 * line and the kill switch with it: the worst moment to remove the kill switch from reach.
 *
 * Mounted per-route rather than on the root, so the boundary sits inside `AppShell`'s `<Outlet />`
 * and everything around the outlet survives. The root is deliberately left without one — see
 * `router.tsx`.
 *
 * The stack is expanded, never behind a press: the reader is the person who will fix it or paste it
 * to whoever does, and a disclosure triangle buys nothing.
 */
export function RouteError({ error }: RouteErrorProps) {
  const message = error instanceof Error ? error.message : String(error);
  // Only a real `Error` carries one. V8 already prefixes the stack with the message; the report
  // repeats it anyway rather than reasoning about which engine formatted which.
  const stack =
    error instanceof Error && typeof error.stack === "string" ? error.stack : "";
  const report = stack === "" ? message : `${message}\n${stack}`;

  // The same feature detection `ui/CopyOnce.tsx` does, and for the same two
  // reasons: jsdom has no `navigator.clipboard`, and a locked-down webview can
  // be missing one it looks like it has.
  const canCopy =
    typeof navigator !== "undefined" &&
    navigator.clipboard !== undefined &&
    typeof navigator.clipboard.writeText === "function";

  return (
    <div className="app-route-error">
      <PageHeader
        title="This page could not be drawn"
        headline="Everything around this page is still working: the rail, the connection line and the kill switch are where you left them. What follows is what the page itself threw."
      />
      <ErrorNote>{message}</ErrorNote>
      {stack === "" ? null : <pre className="app-route-error-stack">{stack}</pre>}
      <div className="app-route-error-actions">
        <Link to="/" className="ui-button ui-button-link">
          Back to Home
        </Link>
        {canCopy ? (
          <CopyButton value={report} label="this report" />
        ) : (
          /* Not an error state — the report above is selectable text either way.
             `CopyOnce` swaps its button for this same sentence for this same
             reason, and the class is the one that already styles it. */
          <p className="ui-copy-once-fallback">
            Select the report above and copy it. This window cannot copy for you.
          </p>
        )}
      </div>
    </div>
  );
}
