import { useCallback, useState, type ReactNode } from "react";
import { isApiRefusal } from "../data/client";
import { useForgetSecret, useMachineSecrets, useStoreSecret, type MachineSecret } from "../data/secrets";
import type { SettingIndexRow } from "../data/settings";
import { SettingsForm } from "../settings/SettingsForm";
import { DOCUMENT_GROUPS, documentLabel } from "../settings/documents";
import { Button, ConfirmButton, ErrorNote, RefusalNote, Rows, SettingsSection, Skeleton, StateBadge, Tip } from "../ui";
import { fieldLabel } from "../settings/schema";
import { AreaPrinciples } from "./AreaPrinciples";
import { EngineOptIn } from "./EngineOptIn";
import { DistillerModel } from "./DistillerModel";
import { CaptureWait, DistillerSources } from "./CaptureWait";
import { CapacityNumbers } from "./CapacityNumbers";
import { EmbeddingModel } from "./EmbeddingModel";
import { DAEMON_NAME } from "../copy";
import type { MachineSectionState } from "./machineSections";

/**
 * This machine's settings: the pane of the section or document that is open. The list that opens them is
 * the System page's `SettingsNav`; both read `useMachineSections`.
 *
 * General, Brain and Agents save as they are changed. Every other entry is a document whose author is the
 * daemon, drawn by `SettingsForm` from the schema the núcleo serves with it, so nothing here knows what a
 * pillar contains.
 *
 * # What is fetched, and when
 *
 * The index is enough to draw the list. A document's own `GET` waits until it is first opened, so opening
 * this screen does not cost a request per pillar. Once opened a section stays mounted and is only hidden,
 * so a half-written document survives a look at another one.
 */
export function MachineSettings({
  general,
  machine,
  onDirty,
}: {
  /** What the General section holds: the panels the screen owns (theme, daemon, quota notch). */
  general?: ReactNode;
  machine: MachineSectionState;
  /** Told when a document gains or loses an unsaved draft. */
  onDirty: (area: string, dirty: boolean) => void;
}) {
  const secrets = useMachineSecrets();
  const { rows, current, waiting, error } = machine;

  // Every section opened so far, the current one included.
  const [opened, setOpened] = useState<ReadonlySet<string>>(new Set([current]));
  if (!opened.has(current)) setOpened(new Set([...opened, current]));

  const ownSecrets = (name: string) => (secrets.data?.secrets ?? []).filter((secret) => secret.area === name);

  const pane = (id: string, children: ReactNode) =>
    opened.has(id) ? (
      <div key={id} className="st-pane-body" hidden={id !== current}>
        {children}
      </div>
    ) : null;

  return (
    <>
      {error != null &&
        (isApiRefusal(error) ? (
          <RefusalNote refusal={error} />
        ) : (
          <ErrorNote>the {DAEMON_NAME} is not responding: nothing is known about this machine's settings</ErrorNote>
        ))}
      {pane("general", general)}
      {pane(
        "brain",
        <>
          <SettingsSection title="Models">
            <Rows label="Models">
              <DistillerModel />
              <EmbeddingModel />
            </Rows>
          </SettingsSection>
          <SettingsSection title="Capture questions">
            <Rows label="Capture questions">
              <CaptureWait />
            </Rows>
          </SettingsSection>
          <SettingsSection title="Ingest">
            <Rows label="Ingest">
              <DistillerSources />
            </Rows>
          </SettingsSection>
        </>,
      )}
      {pane(
        "agents",
        <>
          <SettingsSection title="Engines">
            <Rows label="Engines">
              <EngineOptIn engine="agy" label="Antigravity CLI (agy)" />
            </Rows>
          </SettingsSection>
          <SettingsSection title="Capacity">
            <Rows label="Capacity">
              <CapacityNumbers />
            </Rows>
          </SettingsSection>
          <SettingsSection title="Area principles">
            <Rows label="Area principles">
              <AreaPrinciples />
            </Rows>
          </SettingsSection>
        </>,
      )}
      {waiting ? <Skeleton label={`Reading ${documentLabel(current)}`} lines={6} /> : null}
      {rows.map((row) =>
        pane(row.name, <DocumentPane row={row} onDirty={onDirty} secrets={ownSecrets(row.name)} />),
      )}
    </>
  );
}

/** One document and, after it, the credentials that are the second half of the same decision. */
function DocumentPane({
  row,
  secrets,
  onDirty,
}: {
  row: SettingIndexRow;
  secrets: MachineSecret[];
  onDirty: (area: string, dirty: boolean) => void;
}) {
  const name = row.name;
  const onFormDirty = useCallback((dirty: boolean) => onDirty(name, dirty), [onDirty, name]);

  return (
    <section className="st-document">
      <SettingsForm
        scope="machine"
        name={name}
        layout="list"
        heading={documentLabel(name)}
        groups={DOCUMENT_GROUPS[name]}
        takesEffect={row.takes_effect}
        onDirty={onFormDirty}
      />
      {secrets.length > 0 && (
        <div className="set-group">
          <div className="set-group-title">
            <h3>Credentials</h3>
          </div>
          <div className="set-list">
            {secrets.map((secret) => (
              <SecretControl key={secret.key} secret={secret} compact />
            ))}
          </div>
        </div>
      )}
    </section>
  );
}

/**
 * One credential: whether it is set, a box to set it, and a way to forget it.
 *
 * It sits inside the panel for its own area rather than in a list of its own,
 * which the núcleo makes safe to rely on — a test there asserts every credential
 * names an area that has a settings file. The pairing is the useful one: a
 * mailbox and its password are one decision, and putting them on two screens is
 * how somebody configures half of a pillar and cannot see why it is still off.
 *
 * The value is write-only, everywhere. There is no route that serves one back,
 * the input is cleared the moment it is accepted, and `present` is the only
 * thing this ever renders about a stored credential.
 */
export function SecretControl({ secret, compact = false }: { secret: MachineSecret; compact?: boolean }) {
  const store = useStoreSecret();
  const forget = useForgetSecret();
  const [value, setValue] = useState("");
  // What just happened, said in a live region: an emptied input is not an announcement.
  const [outcome, setOutcome] = useState<"stored" | "forgotten" | null>(null);

  // "unknown" is not the same as "not set", and acting on the two differs: one wants a
  // credential pasted, the other wants somebody to look at the store.
  const badge = compact ? (
    <span className={secret.present === true ? "sy-secret-state" : "sy-secret-state sy-secret-state-missing"}>
      {secret.present === true ? "Set" : secret.present === false ? "Not set" : "Unknown"}
    </span>
  ) : (
    <StateBadge
      domain="credential"
      state={secret.present === true ? "set" : secret.present === false ? "unset" : "unknown"}
    />
  );
  // Compact (a row inside a card): the key without its area prefix, as a label, and its state as plain words.
  const prefix = `${secret.area.slice(secret.area.lastIndexOf("/") + 1)}-`;
  const bare = (secret.key.startsWith(prefix) ? secret.key.slice(prefix.length) : secret.key).replace(/-/g, "_");
  const shownKey = compact ? fieldLabel(bare) : secret.key;

  return (
    <div className={compact ? "sy-secret sy-secret-compact" : "sy-secret"}>
      <div className="sy-secret-head">
        <span className="sy-secret-key">{shownKey}</span>
        <Tip tip={secret.what} name={`About ${secret.key}`} persist />
        {badge}
      </div>
      <div className="sy-setting-controls">
        <input
          type="password"
          className="sy-secret-input"
          aria-label={secret.key}
          autoComplete="off"
          spellCheck={false}
          value={value}
          placeholder={secret.present === true ? "Replace" : "Paste here"}
          onChange={(event) => {
            setValue(event.target.value);
            setOutcome(null);
          }}
        />
        <Button
          disabled={value === "" || store.isPending}
          onClick={() => {
            store.mutate(
              { key: secret.key, value },
              // Cleared on success only. Clearing it on failure would take away
              // what somebody pasted along with the error telling them why.
              { onSuccess: () => { setValue(""); setOutcome("stored"); } },
            );
          }}
        >
          {store.isPending ? "Storing…" : "Set"}
        </Button>
        {secret.present === true && (
          <ConfirmButton
            // Danger: forgetting a credential destroys the only copy the núcleo holds.
            variant="danger"
            intent={compact ? undefined : "stop"}
            label="Forget"
            confirmLabel="Forget it"
            /* Said, not drawn: the key is on the line above, and drawn into the armed
               label it made the button wider than the box it is for. */
            sayAs={`Forget ${secret.key}`}
            onConfirm={() => {
              forget.mutate(secret.key, { onSuccess: () => { setOutcome("forgotten"); } });
            }}
          />
        )}
      </div>
      <p className="sy-meta" role="status">
        {outcome === "stored" && "stored"}
        {outcome === "forgotten" && "forgotten"}
      </p>
      {store.error != null &&
        (isApiRefusal(store.error) ? (
          <RefusalNote refusal={store.error} />
        ) : (
          <ErrorNote>the {DAEMON_NAME} is not responding: nothing was stored</ErrorNote>
        ))}
      {/* The destructive half fails as loudly as the other: a Forget that silently did
          nothing leaves the credential set while the button goes back to normal. */}
      {forget.error != null &&
        (isApiRefusal(forget.error) ? (
          <RefusalNote refusal={forget.error} />
        ) : (
          <ErrorNote>the {DAEMON_NAME} is not responding: nothing was forgotten</ErrorNote>
        ))}
    </div>
  );
}
