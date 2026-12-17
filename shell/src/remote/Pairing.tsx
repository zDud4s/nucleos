import { useEffect, useState, type FormEvent } from "react";
import { useGuardedAction } from "../lib/useGuardedAction";
import { Button } from "../ui/Button";
import { Disclosure } from "../ui/Disclosure";
import { ErrorNote } from "../ui/ErrorNote";
import { Field } from "../ui/Field";
import { PasskeyEnrol } from "./StepUp";
import { pair, type RemoteSession } from "./session";

export function defaultDeviceName(): string {
  const platform = typeof navigator === "undefined" ? "" : navigator.platform;
  return platform.trim() === "" ? "Browser" : platform.trim();
}

/** The Chromium `beforeinstallprompt` event, which lib.dom does not type. */
interface InstallPromptEvent extends Event {
  prompt: () => Promise<void>;
}

/** iPhone/iPad, not yet installed: there is no install event, only Share > Add to Home Screen. */
export function isIosNotInstalled(): boolean {
  if (typeof navigator === "undefined") return false;
  const ua = navigator.userAgent;
  // iPadOS 13+ reports a Mac user agent; touch points tell it apart.
  const ios = /iPhone|iPad|iPod/.test(ua) || (/Macintosh/.test(ua) && navigator.maxTouchPoints > 1);
  const standalone = (navigator as Navigator & { standalone?: boolean }).standalone;
  return ios && standalone !== true;
}

/** The install prompt the browser offers (Android/Chrome), held until the user taps "Instalar". */
function useInstallPrompt(): InstallPromptEvent | null {
  const [event, setEvent] = useState<InstallPromptEvent | null>(null);
  useEffect(() => {
    const onPrompt = (e: Event) => {
      e.preventDefault();
      setEvent(e as InstallPromptEvent);
    };
    const onInstalled = () => setEvent(null);
    window.addEventListener("beforeinstallprompt", onPrompt);
    window.addEventListener("appinstalled", onInstalled);
    return () => {
      window.removeEventListener("beforeinstallprompt", onPrompt);
      window.removeEventListener("appinstalled", onInstalled);
    };
  }, []);
  return event;
}

/** Keep what a pairing code can contain; the daemon normalises, this only makes the field forgiving. */
function tidy(raw: string): string {
  return raw.replace(/\s+/g, "").toUpperCase();
}

/**
 * The screen before the app: enter the code the desktop shows (`XXXXX-XXXXX`) and name this browser.
 */
export function Pairing({ onPaired }: { onPaired: (session: RemoteSession) => void }) {
  const [code, setCode] = useState("");
  const [deviceName, setDeviceName] = useState(defaultDeviceName);
  const [error, setError] = useState<string | null>(null);
  // An owner goes on to register a passkey before the app opens; anyone else goes straight in.
  const [enrolling, setEnrolling] = useState<RemoteSession | null>(null);
  const installEvent = useInstallPrompt();
  const [ios] = useState(isIosNotInstalled);
  // A pairing code is single-use, so a second in-flight submit would burn it for nothing:
  // further runs while one is pending share its promise.
  const { run: runPair, pending: busy } = useGuardedAction(() => pair(tidy(code), deviceName));

  async function submit(event: FormEvent) {
    event.preventDefault();
    if (busy || tidy(code) === "") return;
    setError(null);
    const result = await runPair();
    switch (result.kind) {
      case "ok":
        if (result.session.owner) setEnrolling(result.session);
        else onPaired(result.session);
        return;
      case "invalid_code":
        setError("That code was not accepted. Check it against the one on the desktop, or generate a new one.");
        return;
      case "slow_down":
        setError(
          result.retryAfter === null
            ? "Too many attempts. Wait a moment and try again."
            : `Too many attempts. Try again in ${result.retryAfter} seconds.`,
        );
        return;
      case "network":
        setError("The gateway could not be reached. Check the connection and try again.");
        return;
    }
  }

  if (enrolling !== null) return <PasskeyEnrol onDone={() => onPaired(enrolling)} />;

  return (
    <main className="remote-pairing">
      <form onSubmit={submit} className="remote-pairing-form" aria-label="Pair this browser">
        <h1>Pair this browser</h1>
        <p title="Enter the code shown in NucleOS on your computer, under Remote devices.">
          Enter the pairing code
        </p>
        <Field label="Pairing code">
          <input
            value={code}
            onChange={(event) => setCode(event.target.value)}
            placeholder="XXXXX-XXXXX"
            autoComplete="one-time-code"
            autoCapitalize="characters"
            spellCheck={false}
          />
        </Field>
        <Field label="Device name">
          <input value={deviceName} onChange={(event) => setDeviceName(event.target.value)} autoComplete="off" />
        </Field>
        {error === null ? null : <ErrorNote>{error}</ErrorNote>}
        <Button type="submit" variant="primary" disabled={busy || tidy(code) === ""}>
          {busy ? "Pairing…" : "Pair"}
        </Button>
        {installEvent === null ? null : (
          <Button
            onClick={() => {
              void installEvent.prompt();
            }}
          >
            Instalar
          </Button>
        )}
        {ios ? (
          <Disclosure label="Instalar">
            <p>Share &gt; Add to Home Screen. Then pair inside the installed app.</p>
          </Disclosure>
        ) : null}
      </form>
    </main>
  );
}
