import { useEffect, useState, type FormEvent } from "react";
import { ApiRefusal, isApiRefusal } from "../data/client";
import {
  useBecomeCentral,
  useCentralProjects,
  useCentralState,
  useJoinCentral,
  useLeaveCentral,
  useStopCentral,
  type CentralState,
} from "../data/central";
import { POLL } from "../data/poll";
import {
  useCreatePairingCode,
  useRemoteDevices,
  useRemoteSetup,
  useRevokeDevice,
  type PairingCode,
  type RemoteDevice,
} from "../data/remote";
import { DAEMON_NAME } from "../copy";
import {
  Button,
  Callout,
  ConfirmButton,
  CopyButton,
  CopyOnce,
  ErrorNote,
  Field,
  RefusalNote,
  RelativeTime,
  Row,
  Rows,
  SettingsCard,
  SettingsRow,
  SettingsSection,
  Skeleton,
  Tip,
  toastManager,
} from "../ui";
import { SetupWizard } from "./RemoteDevices";

const ABOUT =
  "Linked machines work on the same projects through one central. They share project files, memory and decisions. Anything holding a secret stays on the machine it came from.";

const SENTENCES: Record<string, string> = {
  invalid_origin: "That address cannot be used: it must be https://host with no path.",
  pairing_refused: "That code was not accepted. It may have expired or been used: create a new one on the central.",
  central_unreachable:
    "The central could not be reached. Check that it is on and that both machines are on the same tailnet.",
  hello_refused:
    "The central refused this machine. Check that it is still set as the central, then create a new code there.",
  central_cannot_join: "This machine is a central. Stop being the central before joining another one.",
  remote_disabled: "Remote access is off. Turn it on, then create the code.",
  invalid_device_name: "A machine name is 1–64 printable characters.",
};

/** Says why an action did not happen. Every press gets its answer, so nothing is deduplicated. */
function explain(error: unknown) {
  if (error instanceof ApiRefusal) {
    const detail = error.detail === error.code ? "" : error.detail;
    toastManager.add({
      type: "info",
      title: SENTENCES[error.code] ?? (detail || `the ${DAEMON_NAME} refused this`),
      description: error.code,
    });
  } else {
    toastManager.add({ type: "error", title: `the ${DAEMON_NAME} is not responding: nothing was changed` });
  }
}

/** Sets this machine as the central of the others, or links it to one. */
export function LinkedMachines() {
  const state = useCentralState();
  return (
    <SettingsSection title="Linked machines" tip={<Tip name="About linked machines" tip={ABOUT} />}>
      {state.data !== undefined ? (
        <Role state={state.data} />
      ) : state.error === null ? (
        <Skeleton label="Reading this machine's role" lines={3} />
      ) : (
        <SettingsCard>
          <p className="st-card-note st-quiet">This machine&apos;s role could not be read</p>
          {isApiRefusal(state.error) ? (
            <RefusalNote refusal={state.error} />
          ) : (
            <ErrorNote onRetry={() => void state.refetch()}>
              the linked machines could not be read: the {DAEMON_NAME} is not responding
            </ErrorNote>
          )}
        </SettingsCard>
      )}
    </SettingsSection>
  );
}

function Role({ state }: { state: CentralState }) {
  if (state.role === "central") return <Central />;
  if (state.role === "node" && state.link !== null) {
    return state.link.refused ? <Refused origin={state.link.origin} /> : <Linked origin={state.link.origin} />;
  }
  return <Unlinked />;
}

function Unlinked() {
  const become = useBecomeCentral();
  return (
    <SettingsCard>
      <Rows label="Role of this machine">
        <SettingsRow
          label="Use this machine as the central"
          tip={<Tip name="About the central" tip="The other machines connect to it, so pick one that stays on." />}
        >
          <Button
            variant="ghost"
            disabled={become.isPending}
            onClick={() => become.mutate(undefined, { onError: explain })}
          >
            Set as central
          </Button>
        </SettingsRow>
      </Rows>
      <JoinForm label="Or join a central at" />
    </SettingsCard>
  );
}

function JoinForm({ label, address = "" }: { label: string; address?: string }) {
  const join = useJoinCentral();
  const [origin, setOrigin] = useState(address);
  const [code, setCode] = useState("");

  function submit(event: FormEvent) {
    event.preventDefault();
    if (join.isPending || origin.trim() === "" || code === "") return;
    join.mutate({ origin: origin.trim(), code }, { onError: explain });
  }

  return (
    <form className="sy-mint-form" aria-label="Join a central" onSubmit={submit}>
      <Field label={label}>
        <input
          type="text"
          placeholder="https://studio-pc.example.ts.net"
          autoComplete="off"
          spellCheck={false}
          value={origin}
          onChange={(event) => setOrigin(event.target.value)}
        />
      </Field>
      <Field label="Pairing code">
        <input
          type="text"
          className="sy-pairing-input"
          placeholder="XXXXX-XXXXX"
          autoComplete="one-time-code"
          autoCapitalize="characters"
          spellCheck={false}
          value={code}
          onChange={(event) => setCode(event.target.value.replace(/\s+/g, "").toUpperCase())}
        />
      </Field>
      <Button type="submit" variant="ghost" disabled={join.isPending || origin.trim() === "" || code === ""}>
        {join.isPending ? "Joining…" : "Join"}
      </Button>
    </form>
  );
}

/** A code on screen, and the newest machine there was when it was made: a later one answers it. */
interface Offer {
  code: PairingCode;
  after: number;
}

const newest = (machines: readonly RemoteDevice[]) => Math.max(0, ...machines.map((machine) => machine.id));

function Central() {
  const setup = useRemoteSetup();
  const create = useCreatePairingCode();
  const stop = useStopCentral();
  const [name, setName] = useState("");
  const [offer, setOffer] = useState<Offer | null>(null);
  const devices = useRemoteDevices(offer === null ? POLL.slow : POLL.fast);
  const machines = devices.data?.filter((device) => device.kind === "node" && device.revoked_at === null);
  const joined = offer === null ? undefined : machines?.find((machine) => machine.id > offer.after);

  useEffect(() => {
    if (joined === undefined) return;
    toastManager.add({ type: "success", title: `Linked ${joined.name}` });
    setOffer(null);
  }, [joined]);

  function offerCode(deviceName: string) {
    if (create.isPending || machines === undefined) return;
    const after = newest(machines);
    create.mutate(
      { device_name: deviceName, access_level: "read-only", kind: "node" },
      {
        onSuccess: (code) => {
          setOffer({ code, after });
          setName("");
        },
        onError: explain,
      },
    );
  }

  const address = setup.data?.enabled === true ? setup.data.public_origin : null;
  return (
    <>
      {offer !== null && (
        <Code
          key={offer.code.code}
          code={offer.code}
          address={address}
          onRenew={() => offerCode(offer.code.device_name)}
          onDismiss={() => setOffer(null)}
        />
      )}
      <SettingsCard>
        <Rows label="Role of this machine">
          <SettingsRow label="This machine">
            <span className="st-value">Central</span>
            <ConfirmButton
              label="Stop being the central"
              confirmLabel="Stop and unlink all"
              variant="danger"
              disabled={stop.isPending}
              onConfirm={() => stop.mutate(undefined, { onError: explain })}
            />
          </SettingsRow>
          {address !== null && (
            <SettingsRow label="Address" stacked>
              <span className="st-value">{address}</span>
              <CopyButton value={address} label="the address" spoken={false} />
            </SettingsRow>
          )}
        </Rows>
        {/* The other machines arrive through remote access, so nothing is offered before it is on. */}
        {setup.data !== undefined && address === null && <SetupWizard setup={setup.data} />}
        {setup.isError && setup.data === undefined && (
          <p className="st-card-note st-quiet">Remote access could not be read</p>
        )}
        {address !== null && (
          <form
            className="sy-mint-form"
            aria-label="Link a machine"
            onSubmit={(event) => {
              event.preventDefault();
              if (name.trim() !== "") offerCode(name.trim());
            }}
          >
            <Field label="Machine name">
              <input
                type="text"
                placeholder="e.g. Laptop"
                maxLength={64}
                value={name}
                onChange={(event) => setName(event.target.value)}
              />
            </Field>
            <Button
              type="submit"
              variant="ghost"
              disabled={create.isPending || machines === undefined || name.trim() === ""}
            >
              Create code
            </Button>
          </form>
        )}
        {machines === undefined ? (
          <p className="st-card-note st-quiet">
            {devices.isError ? "The linked machines could not be read" : "Reading the linked machines"}
          </p>
        ) : machines.length === 0 ? (
          <p className="st-card-note st-quiet">No machine linked</p>
        ) : (
          <div className="sy-list-scroll" tabIndex={0}>
            <Rows label="Linked machines">
              {machines.map((machine) => (
                <MachineRow key={machine.id} machine={machine} />
              ))}
            </Rows>
          </div>
        )}
      </SettingsCard>
    </>
  );
}

function MachineRow({ machine }: { machine: RemoteDevice }) {
  const revoke = useRevokeDevice();
  return (
    <Row className="sy-token-row">
      <span className="sy-token-name" title={machine.name}>
        {machine.name}
      </span>
      <span className="sy-token-meta" />
      <span className="sy-token-meta">
        {machine.last_seen_at !== null ? (
          <>
            seen <RelativeTime at={machine.last_seen_at} />
          </>
        ) : (
          <>
            paired <RelativeTime at={machine.created_at} />, never seen
          </>
        )}
      </span>
      <div className="sy-token-action">
        <ConfirmButton
          label="Remove"
          confirmLabel="Really remove"
          restName={`Remove ${machine.name}`}
          armedName={`Really remove ${machine.name}`}
          sayAs={`Remove ${machine.name}`}
          variant="danger"
          disabled={revoke.isPending}
          onConfirm={() => revoke.mutate(machine.id, { onError: explain })}
        />
      </div>
    </Row>
  );
}

function Code({
  code,
  address,
  onRenew,
  onDismiss,
}: {
  code: PairingCode;
  address: string | null;
  onRenew: () => void;
  onDismiss: () => void;
}) {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    const timer = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(timer);
  }, []);
  const left = Math.max(0, Math.ceil((Date.parse(code.expires_at) - now) / 1000));

  if (left === 0) {
    return (
      <Rows label="Pairing code">
        <SettingsRow label={`The code for ${code.device_name} expired`}>
          <Button variant="quiet" onClick={onDismiss}>
            Dismiss
          </Button>
          <Button variant="ghost" onClick={onRenew}>
            New code
          </Button>
        </SettingsRow>
      </Rows>
    );
  }
  return (
    <SettingsCard>
      <div className="st-card-note sy-pairing">
        <CopyOnce value={code.code} label={`the pairing code for ${code.device_name}`} onDismiss={onDismiss} />
        <p className="st-value">
          Expires in {Math.floor(left / 60)}:{String(left % 60).padStart(2, "0")}
          <Tip
            name="About this code"
            persist
            tip={`Single use. On ${code.device_name}, open System, Linked machines, and join ${address ?? "this machine's address"} with this code.`}
          />
        </p>
      </div>
    </SettingsCard>
  );
}

function Linked({ origin }: { origin: string }) {
  const leave = useLeaveCentral();
  const synced = useCentralProjects().data?.synced_at ?? null;
  return (
    <Rows label="Link">
      <SettingsRow label="Central">
        <span className="st-value">{origin}</span>
        <ConfirmButton
          label="Leave"
          confirmLabel="Really leave"
          sayAs="Leave the central"
          variant="danger"
          disabled={leave.isPending}
          onConfirm={() => leave.mutate(undefined, { onError: explain })}
        />
      </SettingsRow>
      <SettingsRow
        label="Last sync"
        tip={
          <Tip
            name="About leaving"
            tip="If this machine leaves, what was already copied here stays. The central lists it until it is removed there."
          />
        }
      >
        <span className="st-value">{synced === null ? "Not yet" : <RelativeTime at={synced} />}</span>
      </SettingsRow>
    </Rows>
  );
}

function Refused({ origin }: { origin: string }) {
  const leave = useLeaveCentral();
  return (
    <SettingsCard>
      <div className="st-card-note">
        <Callout tone="danger" title="The central no longer accepts this machine">
          Nothing syncs until it joins again with a new code.
        </Callout>
      </div>
      <JoinForm label="Central address" address={origin} />
      <Rows label="Link">
        <SettingsRow label="Or keep working on its own">
          <Button
            variant="quiet"
            disabled={leave.isPending}
            onClick={() => leave.mutate(undefined, { onError: explain })}
          >
            Forget the central
          </Button>
        </SettingsRow>
      </Rows>
    </SettingsCard>
  );
}
