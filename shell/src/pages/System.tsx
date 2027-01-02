import { useCallback, useEffect, useState, type ComponentProps, type ReactNode } from "react";
import { ChevronDown, ChevronRight } from "lucide-react";
import { Link, useNavigate, useParams, useSearch } from "@tanstack/react-router";
import { validateSystemSearch } from "./systemSearch";
import { apiFetch, isApiRefusal } from "../data/client";
import { keys } from "../data/keys";
import { registerPrefetcher } from "../lib/prefetch";
import { formatBytes } from "../data/files";
import { routeTriple, useRouteReport, type RoutePair } from "../data/route";
import { NotchProviders } from "./NotchProviders";
import { ClaudeRunCaps } from "./ClaudeRunCaps";
import { AppearanceSettings } from "./AppearanceSettings";
import {
  scopeEngaged,
  useScopedKills,
  useSetScopedKill,
} from "../data/autopilot";
import { useMailCursor } from "../data/mail";
import {
  isAggregateTimeout,
  sidecarKeyOf,
  subsystemCounts,
  useApiTokens,
  useBackups,
  useBudget,
  useCalendarConfig,
  useEmailConfig,
  useMintToken,
  usePiiTally,
  useProjects,
  useQuotaBrake,
  useRevokeToken,
  useSetBudget,
  useSetQuotaBrake,
  useSidecars,
  useStageCompaction,
  useStageRestore,
  useStorage,
  useSystemHealth,
  useTakeBackup,
  useVoiceConfig,
  type ApiTokenLevel,
  type ApiTokenSummary,
  type BackupInfo,
  type BudgetChange,
  type BudgetView,
  type CreatedApiToken,
  type HealthReadout,
  type PiiTallyRow,
  type QuotaBrakeView,
  type SidecarState,
  type SubsystemReadout,
} from "../data/system";
import {
  Button,
  Callout,
  ConfirmButton,
  CopyButton,
  CopyOnce,
  Drawer,
  ErrorNote,
  type Fact,
  Facts,
  Field,
  IconButton,
  Meter,
  PageHeader,
  RefusalNote,
  RelativeTime,
  Row,
  Rows,
  SaveActions,
  Select,
  SettingsCard,
  SettingsRow,
  SettingsSection,
  Skeleton,
  StateBadge,
  Switch,
  Table,
  Td,
  Th,
  Tip,
  toastManager,
} from "../ui";
import { LinkedMachines } from "../system/LinkedMachines";
import { RemoteDevices } from "../system/RemoteDevices";
import { levelName } from "../system/levelLabel";
import { Autostart } from "../system/Autostart";
import { RestartDaemon } from "../system/RestartDaemon";
import { MachineSettings, SecretControl } from "./MachineSettings";
import { SettingsNav } from "./SettingsNav";
import { useMachineSections } from "./machineSections";
import { useMachineSecrets } from "../data/secrets";
import { SettingsForm } from "../settings/SettingsForm";
import type { SettingsGroup } from "../settings/FieldNode";
import { ChannelsView, type ChannelConfigEntry } from "./ChannelsView";
import { RestartSidecar } from "../channels/RestartSidecar";
import { NotificationsView } from "./NotificationsView";
import { AccountsView } from "./systemAccounts/AccountsView";
import "./system.css";

/** Hovering "System" in the sidebar warms the autopilot budget, the first reading on the page. */
registerPrefetcher("/system", (qc) =>
  qc.prefetchQuery({
    queryKey: keys.autopilot.budget,
    queryFn: () => apiFetch<BudgetView>("/autopilot/budget"),
    staleTime: 5_000,
  }),
);
import { DAEMON_NAME } from "../copy";
import { percentText } from "../lib/format";
import { plural } from "../lib/plural";
import { BackupRowsSkeleton, PiiTableSkeleton, TokenRowsSkeleton } from "../system/SkeletonLists";

/**
 * System — the machine's own state, not a project's.
 *
 * One list on the left (`SettingsNav`) and the open view beside it. The health view (the daemon's own subsystem readout and the sidecars'
 * liveness) with the project brakes and the editable budget; backups (snapshots,
 * staged restore, the PII tally); tokens (mint and revoke API tokens with a
 * show-once secret); linked machines (this machine's role and the machines on the
 * same central). Health data is read off `data/system.ts`'s
 * `useSystemHealth`/`useSidecars` — the ONE health query in the app, which every
 * pillar's own health reading (Browser's included) narrows rather than asking again.
 *
 * `/settings` serves the whole of this machine's settings as documents whose
 * author is the daemon rather than any project, so every pillar can be configured
 * here. The config index shows what the daemon is RUNNING, which differs from what
 * is stored whenever the two have drifted.
 *
 * The notifications tab edits which feed kinds still reach a channel — a
 * preference the núcleo stores and the sidecar obeys.
 */

/** The views, in the order they read. */
const VIEWS = ["health", "limits", "backups", "tokens", "machines", "channels", "notifications", "accounts", "settings"] as const;
export type SystemView = (typeof VIEWS)[number];

const VIEW_LABEL: Record<SystemView, string> = {
  health: "Health",
  limits: "Limits",
  backups: "Backups",
  // The slug stays `tokens`: routes and links elsewhere use /system/tokens.
  tokens: "Access",
  machines: "Linked machines",
  channels: "Channels",
  notifications: "Notifications",
  accounts: "Accounts",
  // Not a row of its own in the list: its sections are (`SettingsNav`).
  settings: "Machine",
};

/** The views with a row in the page's list; Machine is there as its sections. */
const NAV_VIEWS = VIEWS.filter((id) => id !== "settings").map((id) => ({ id, label: VIEW_LABEL[id] }));

/**
 * A `$view` param as one of the views.
 *
 * Falls back to `health` rather than refusing: a route parameter is a string,
 * anybody can type one, and a typo in a path is not a missing page.
 */
export function normaliseView(raw: string | undefined): SystemView {
  const candidate = (raw ?? "").trim().toLowerCase();
  return (VIEWS as readonly string[]).includes(candidate)
    ? (candidate as SystemView)
    : "health";
}

export { validateSystemSearch };

export function System() {
  const params = useParams({ strict: false }) as { view?: string };
  const view = normaliseView(params.view);
  const { channel, section } = validateSystemSearch(useSearch({ strict: false }) as Record<string, unknown>);
  const navigate = useNavigate();
  const health = useSystemHealth();
  const sidecars = useSidecars();
  const machine = useMachineSections(section);
  const [machineOpened, setMachineOpened] = useState(view === "settings");
  if (view === "settings" && !machineOpened) setMachineOpened(true);
  // Which documents have an unsaved draft: without this a half-written one is invisible once another is open.
  const [unsaved, setUnsaved] = useState<ReadonlySet<string>>(new Set());
  const markDirty = useCallback((area: string, dirty: boolean) => {
    setUnsaved((previous) => {
      if (previous.has(area) === dirty) return previous;
      const next = new Set(previous);
      if (dirty) next.add(area);
      else next.delete(area);
      return next;
    });
  }, []);

  return (
    <>
      <PageHeader title="System" headline={headlineNodeFor(health.data)} reserveHeadline ruled={false} />
      <div className="st-page">
        <SettingsNav views={NAV_VIEWS} view={view} machine={machine} unsaved={unsaved} />
        <div className="st-pane">
          {view !== "settings" && (
            <div className="st-pane-body">
              {view === "health" && (
                <HealthView health={health} sidecars={sidecars} />
              )}
              {view === "limits" && (
                <>
                  <SpendBrakesPanel />
                  <BudgetPanel trail={<ClaudeRunCaps />} />
                </>
              )}
              {view === "backups" && <BackupsView />}
              {view === "tokens" && <TokensView />}
              {view === "machines" && <LinkedMachines />}
              {view === "channels" && <ChannelsView configs={RUNNING_CONFIGS} />}
              {view === "accounts" && <AccountsView />}
              {view === "notifications" && (
                <NotificationsView
                  channel={channel}
                  onChannelChange={(next) => {
                    void navigate({
                      to: "/system/$view",
                      params: { view: "notifications" },
                      search: (next === undefined ? {} : { channel: next }) as never,
                    });
                  }}
                />
              )}
            </div>
          )}
          {/* Once opened it stays mounted, so an unsaved draft survives a look at another view. */}
          {machineOpened && (
            <div hidden={view !== "settings"}>
              <MachineSettings
                machine={machine}
                onDirty={markDirty}
                general={
                  <>
                    <AppearanceSettings />
                    <SettingsSection title="Daemon">
                      <Rows label="Daemon">
                        <Autostart />
                        <RestartDaemon />
                      </Rows>
                    </SettingsSection>
                    <NotchProviders />
                  </>
                }
              />
            </div>
          )}
        </div>
      </div>
    </>
  );
}

/**
 * How the daemon is, in one sentence.
 *
 * Exported because Home reads it too, on its fifth stat card. One function, so
 * the two screens cannot describe the same readout differently.
 */
export function headlineFor(readout: HealthReadout | undefined): string | undefined {
  if (readout === undefined) return undefined;
  if (isAggregateTimeout(readout))
    return "the health readout timed out before it measured anything";
  const down = readout.subsystems.filter((row) => row.status === "down").length;
  const degraded = readout.subsystems.filter(
    (row) => row.status === "degraded",
  ).length;
  if (down === 0 && degraded === 0)
    return "every configured subsystem is healthy";
  const parts: string[] = [];
  if (down > 0) parts.push(`${String(down)} down`);
  if (degraded > 0) parts.push(`${String(degraded)} degraded`);
  return parts.join(", ");
}

/** The same sentence as {@link headlineFor}, toned and with a shape when something is wrong. */
export function headlineNodeFor(readout: HealthReadout | undefined): ReactNode {
  const text = headlineFor(readout);
  if (text === undefined) return undefined;
  const wrong =
    readout !== undefined &&
    !isAggregateTimeout(readout) &&
    readout.subsystems.some((row) => row.status === "down" || row.status === "degraded");
  if (!wrong) return text;
  // The triangle is the second signal: colour alone is not a state.
  return (
    <>
      <span className="ui-wrong" aria-hidden="true">▲&nbsp;</span>
      <span className="ui-wrong">{text}</span>
    </>
  );
}

/* ------------------------------------------------------------------ health -- */

function HealthView({
  health,
  sidecars,
}: {
  health: ReturnType<typeof useSystemHealth>;
  sidecars: ReturnType<typeof useSidecars>;
}) {
  return (
    <>
      <HealthReadoutPanel health={health} />
      <SidecarCardsPanel sidecars={sidecars} />
      <RouterReportPanel />
    </>
  );
}

/** A daemon reason as a short phrase: `not-running` reads "Not running", `reason: low-disk-space` "Low disk space". */
function humanizeReason(reason: string): string {
  const words = reason.replace(/^reason:\s*/i, "").replace(/[-_]+/g, " ").trim();
  return words.charAt(0).toUpperCase() + words.slice(1);
}

/** How a subsystem's detail reads in the attention rows and the drawer: the reason, then its tallies. */
function subsystemDetail(row: SubsystemReadout): string {
  const tallies = subsystemCounts(row)
    .filter((count) => !count.instant)
    .map((count) => `${count.label} ${String(count.value)}`);
  const parts = [row.reason === undefined ? null : humanizeReason(row.reason), ...tallies];
  return parts.filter((part) => part !== null).join(" · ");
}

/** The detail beside a state that already says it: "Not configured" next to a disabled badge is one fact twice. */
function attentionDetail(row: SubsystemReadout): string {
  const repeats = row.status === "disabled" && row.reason !== undefined && /not-(configured|enabled)|disabled/.test(row.reason);
  return subsystemDetail(repeats ? { ...row, reason: undefined } : row);
}

/** The first instant a subsystem keeps (a `*_unix` tally), as an ISO time; null when it keeps none. */
function subsystemSince(row: SubsystemReadout): string | null {
  const instant = subsystemCounts(row).find((count) => count.instant);
  return instant === undefined ? null : new Date(instant.value * 1000).toISOString();
}

/** The names that fit the one attention line, and how many are left for "+N more". */
function attentionNames<T>(items: readonly T[], shown: number): { head: T[]; more: number } {
  return { head: items.slice(0, shown), more: Math.max(0, items.length - shown) };
}

function HealthReadoutPanel({
  health,
}: {
  health: ReturnType<typeof useSystemHealth>;
}) {
  const [open, setOpen] = useState(false);
  const ready = health.data !== undefined && !isAggregateTimeout(health.data);
  const rows =
    health.data !== undefined && !isAggregateTimeout(health.data)
      ? [...health.data.subsystems].sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0))
      : [];
  const count = (status: SubsystemReadout["status"]) => rows.filter((row) => row.status === status).length;
  // The sidecar pillars are reported by the Sidecars panel below; the tiles still count them.
  const attention = rows
    .filter((row) => row.status !== "ok" && !row.name.endsWith("_sidecar"))
    .sort(bySubsystemHealth);
  const shown = attention.length > 4 ? attention.slice(0, 3) : attention;
  const stats: Fact[] = [
    { label: "Ok", value: count("ok") },
    { label: "Degraded", value: count("degraded"), tone: count("degraded") > 0 ? "warn" : undefined },
    { label: "Down", value: count("down"), tone: count("down") > 0 ? "danger" : undefined },
    { label: "Disabled", value: count("disabled") },
  ];
  const aside = ready ? (
    <Button variant="quiet" aria-expanded={open} onClick={() => { setOpen(true); }}>
      Details
    </Button>
  ) : undefined;
  return (
    <SettingsSection title="Subsystems" aside={aside}>
      {health.data === undefined && !health.isError && (
        <Skeleton label="Reading the subsystems" variant="cards" count={1} height="4rem" />
      )}
      {health.isError && health.data === undefined && (
        <HealthError error={health.error} />
      )}
      {health.data !== undefined && isAggregateTimeout(health.data) && (
        <Notice tone="paused" role="status">
          The readout timed out.
          <Tip
            name="About the timeout"
            tip="It could not measure anything below the aggregate, so no subsystem was reached. That is not the same as all of them being down."
          />
        </Notice>
      )}
      {ready && (
        <SettingsCard>
          <Facts items={stats} />
          {attention.length === 0 && count("ok") === rows.length && (
            <p className="st-card-note st-quiet">All ok</p>
          )}
          {attention.length > 0 && (
            <Rows label="Subsystems">
              {shown.map((row) => {
                const detail = attentionDetail(row);
                return (
                  <Row key={row.name} className="st-line">
                    <span className="st-line-name" title={row.name}>{humanizeReason(row.name)}</span>
                    {detail !== "" && <span className="st-line-detail" title={detail}>{detail}</span>}
                    <span className="st-line-end">
                      <StateBadge domain="pillar" state={row.status} />
                    </span>
                  </Row>
                );
              })}
              {shown.length < attention.length && (
                <Row className="st-line">
                  <span className="st-line-detail">+{attention.length - shown.length} more</span>
                </Row>
              )}
            </Rows>
          )}
        </SettingsCard>
      )}
      {open && ready && (
        <Drawer title="Subsystems" onClose={() => { setOpen(false); }}>
          <table className="sy-dtable" aria-label="All subsystems">
            <colgroup>
              <col className="sy-dcol-name" />
              <col className="sy-dcol-state" />
              <col />
              <col className="sy-dcol-since" />
            </colgroup>
            <thead>
              <tr>
                <th scope="col">Name</th>
                <th scope="col">State</th>
                <th scope="col">Detail</th>
                <th scope="col">Since</th>
              </tr>
            </thead>
            <tbody>
              {rows.map((row) => {
                const key = sidecarKeyOf(row.name);
                const detail = subsystemDetail(row);
                const since = subsystemSince(row);
                return (
                  <tr key={row.name}>
                    <td className="sy-dtable-mono" title={row.name}>{row.name}</td>
                    <td><StateBadge domain="pillar" state={row.status} /></td>
                    <td>
                      <span className="sy-dtable-detail">
                        <span className="sy-dtable-clip" title={detail}>{detail}</span>
                        {key !== null && row.status === "down" && <RestartSidecar name={key} />}
                      </span>
                    </td>
                    <td className="sy-dtable-num">{since === null ? "" : <RelativeTime at={since} />}</td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </Drawer>
      )}
    </SettingsSection>
  );
}

/** One side of a pair as `model · effort` (the runner is dropped when `dropRunner`), skipping what is unknown. */
function pairLabel(
  runner: string | null,
  model: string | null,
  effort: string | null,
  dropRunner: boolean,
): string {
  const label = routeTriple([dropRunner ? null : runner, model, effort]) ?? "unknown";
  return dropRunner ? label.charAt(0).toUpperCase() + label.slice(1) : label;
}

/**
 * The llm-router over the last thirty days: how much it saw, how often its
 * advice matched what ran, and the pairings that account for the difference.
 *
 * It lives here and not on Runs: it reports on every routed run of the window,
 * ignores the Runs page's filters, and serves a config decision — is `shadow`
 * ready to become `apply`, per surface, in `router.yaml`
 * (`core/src/route_report.rs`)?
 *
 * The Runs page has a run *mode* called "shadow" too (plan mode, no relation), so the
 * panel's tip spells the router's two words out.
 *
 * Loading, a failure (a 404 from an older daemon is one) and an empty window all draw the
 * same panel with one short line, so the page does not shift when the report arrives.
 */
function RouterReportPanel() {
  const report = useRouteReport();
  const data = report.data;
  if (data === undefined || data.runs <= 0) {
    return (
      <SettingsSection title="Router">
        {report.isError ? (
          <SettingsCard><p className="st-card-note st-quiet">Router report unavailable</p></SettingsCard>
        ) : data === undefined ? (
          <Skeleton label="Reading the router report" variant="cards" count={1} height="4rem" />
        ) : (
          <SettingsCard><p className="st-card-note st-quiet">No routed runs in the last 30 days</p></SettingsCard>
        )}
      </SettingsSection>
    );
  }
  // Among shadow runs with advice only: an apply run launched its advice and cannot disagree.
  const shadowAdvised = data.shadow_advised;
  const rate = shadowAdvised > 0 ? percentText(data.matched / shadowAdvised) : "n/a";
  const pairs: RoutePair[] = data.pairs.slice(0, 5);
  const totals: readonly Fact[] = [
    { label: "Routed runs", value: String(data.runs) },
    { label: "Shadow", value: String(data.shadow) },
    { label: "Applied", value: String(data.apply) },
    { label: "With advice", value: String(data.advised) },
    { label: "Match rate", value: rate },
  ];
  return (
    <SettingsSection
      title="Router"
      tip={
        <Tip
          name="About the router"
          tip="Shadow: the router advised and the run kept its own choice. Applied: the run launched the advice. Not the Runs page's shadow mode. Each row counts runs that ran on one model while the router advised another, and how many passed."
        />
      }
      meta={`Last ${String(data.days)} days`}
    >
      <SettingsCard>
      <Facts items={totals} />
      {pairs.length > 0 && (
        <div className="sy-table-scroll">
          <Table label="Runs by model and advice">
            <thead>
              <tr>
                <Th>Ran on</Th>
                <Th>Advised</Th>
                <Th num>Runs</Th>
                <Th num>Passed</Th>
                <Th num>Failed</Th>
              </tr>
            </thead>
            <tbody>
              {pairs.map((pair, index) => {
                const sameRunner = pair.runner === pair.advised_runner;
                return (
                  <tr key={index}>
                    <Td>{pairLabel(pair.runner, pair.model, pair.effort, sameRunner)}</Td>
                    <Td>{pairLabel(pair.advised_runner, pair.advised_model, pair.advised_effort, sameRunner)}</Td>
                    <Td num>{pair.runs}</Td>
                    <Td num>{pair.passed}</Td>
                    <Td num>{pair.failed}</Td>
                  </tr>
                );
              })}
            </tbody>
          </Table>
        </div>
      )}
      </SettingsCard>
    </SettingsSection>
  );
}

function HealthError({ error }: { error: unknown }) {
  if (isApiRefusal(error)) return <RefusalNote refusal={error} />;
  return (
    <ErrorNote>Daemon not responding</ErrorNote>
  );
}

function SidecarCardsPanel({
  sidecars,
}: {
  sidecars: ReturnType<typeof useSidecars>;
}) {
  return (
    <SettingsSection title="Sidecars">
      {sidecars.data === undefined && !sidecars.isError && (
        <Skeleton label="Reading the sidecars" variant="row" count={3} />
      )}
      {sidecars.isError && sidecars.data === undefined && (
        <ErrorNote>Daemon not responding</ErrorNote>
      )}
      {sidecars.data !== undefined && (
        <SettingsCard>
          {sidecars.data.length === 0 ? (
            <p className="st-card-note st-quiet">No sidecar registered</p>
          ) : (
            <Rows label="Sidecars">
              <Row className="sy-sidecar-row sy-sidecar-head">
                <span>Name</span>
                <span>State</span>
                <span>Started</span>
                <span className="sy-sidecar-num">Restarts</span>
                <span />
              </Row>
              {sidecars.data.map((row) => (
                <SidecarCard key={row.name} sidecar={row} />
              ))}
            </Rows>
          )}
        </SettingsCard>
      )}
    </SettingsSection>
  );
}

function SidecarCard({ sidecar }: { sidecar: SidecarState }) {
  // A failure always shows, clipped to one line; the rest of the output waits for the toggle.
  const [open, setOpen] = useState(false);
  const { name, last_failure: failure, last_line: line } = sidecar;
  return (
    <Row className="sy-sidecar-row">
      <span className="sy-sidecar-name" title={name}>{name}</span>
      <span className="sy-sidecar-fact">
        {/* Only a state that is not the normal one gets a badge. */}
        {sidecar.state === "running" ? "Running" : <StateBadge domain="sidecar" state={sidecar.state} />}
      </span>
      <span className="sy-sidecar-fact" data-label="Started">
        {sidecar.started_at !== null && <RelativeTime at={sidecar.started_at} />}
      </span>
      <span className="sy-sidecar-fact sy-sidecar-num" data-label="Restarts">{sidecar.restarts}</span>
      <span className="sy-sidecar-tools">
        {(failure !== null || line !== null) && (
          <IconButton
            icon={open ? ChevronDown : ChevronRight}
            label={`${open ? "Hide" : "Show"} ${name} output`}
            aria-expanded={open}
            onClick={() => { setOpen(!open); }}
          />
        )}
      </span>
      {(failure !== null || open) && (
        <div className={open ? "sy-sidecar-out sy-sidecar-out-open" : "sy-sidecar-out"}>
          {failure !== null && (
            <p className="sy-sidecar-failure" role="alert">
              {failure}
              {sidecar.last_failure_at !== null && (
                <span className="sy-sidecar-when">
                  {" "}
                  <RelativeTime at={sidecar.last_failure_at} />
                </span>
              )}
            </p>
          )}
          {open && line !== null && (
            <p className="sy-sidecar-line">
              <code>{line}</code>
              {sidecar.last_line_at !== null && (
                <span className="sy-sidecar-when">
                  {" "}
                  <RelativeTime at={sidecar.last_line_at} />
                </span>
              )}
            </p>
          )}
          {open && (
            <CopyButton
              value={[failure, line].filter((t) => t !== null).join("\n")}
              label={`Copy ${name} output`}
            />
          )}
        </div>
      )}
    </Row>
  );
}

/* --------------------------------------------------------- project brakes -- */

/**
 * The per-project kill brakes.
 *
 * Renders **only** `("project", id)` scopes — one row per project from
 * `useProjects()`. The trigger brakes (scheduled rules, repo triggers, e-mail
 * triage) stay on Autopilot, and the global switch lives in the frame's
 * footer on every page; a kill switch belongs in exactly one place.
 */
function SpendBrakesPanel() {
  const projects = useProjects();
  const kills = useScopedKills();
  const setKill = useSetScopedKill();
  const [open, setOpen] = useState(false);
  const list = projects.data ?? [];
  const engagedOf = (id: string) => scopeEngaged(kills.data, "project", id);
  const braked = list
    .filter((p) => engagedOf(p.project_id))
    .sort((a, b) => (a.project_id < b.project_id ? -1 : a.project_id > b.project_id ? 1 : 0));
  const attention = attentionNames(braked, 3);
  const loaded = projects.data !== undefined;
  // Always drawn, disabled when there is nothing to list, so the tile is one height for 0 projects too.
  const hint = (
    <Tip
      name="About project brakes"
      persist
      tip={
        <>
          A project brake holds what that project would START; it stops nothing already running. An
          absent row means the daemon was never told, which reads as released. The trigger brakes
          (scheduled rules, repo triggers, e-mail triage) live on <Link to="/autopilot">Autopilot</Link>.
        </>
      }
    />
  );
  const tools = (
    <Button variant="quiet" aria-expanded={open} disabled={!loaded || list.length === 0} onClick={() => { setOpen(true); }}>
      Details
    </Button>
  );
  const dash = <span aria-hidden="true">—</span>;

  return (
    <SettingsSection title="Brakes" label="Spend & brakes" tip={hint} aside={tools}>
      {kills.isError && kills.data === undefined && <SystemListError error={kills.error} what="the project brakes" />}
      {projects.isError && projects.data === undefined && (
        <SystemListError error={projects.error} what="the projects" />
      )}
      <SettingsCard>
        <Facts
          items={[
            { label: "Projects", value: loaded ? list.length : dash },
            { label: "Running", value: loaded ? list.length - braked.length : dash },
            {
              label: "Braked",
              value:
                !loaded || kills.data === undefined ? (
                  dash
                ) : attention.head.length === 0 ? (
                  "None"
                ) : (
                  <span className="sy-strip-braked">
                    {attention.head.map((project) => (
                      <span key={project.project_id} className="sy-attention-item" title={project.project_id}>
                        <span className="sy-dot sy-tone-danger" aria-hidden="true" />
                        {project.project_id}
                      </span>
                    ))}
                    {attention.more > 0 && <span className="sy-attention-more">+{attention.more} more</span>}
                  </span>
                ),
            },
          ]}
        />
      </SettingsCard>
      {open && loaded && (
        <Drawer title="Project brakes" onClose={() => { setOpen(false); }}>
          <table className="sy-dtable" aria-label="All project brakes">
            <colgroup>
              <col />
              <col className="sy-dcol-state" />
              <col className="sy-dcol-action" />
            </colgroup>
            <thead>
              <tr>
                <th scope="col">Project</th>
                <th scope="col">State</th>
                <th scope="col" className="sy-dtable-action">Action</th>
              </tr>
            </thead>
            <tbody>
              {list.map((project) => {
                const engaged = engagedOf(project.project_id);
                return (
                  <tr key={project.project_id}>
                    <td className="sy-dtable-mono" title={project.project_id}>{project.project_id}</td>
                    <td><StateBadge domain="brake" state={engaged ? "held" : "released"} /></td>
                    <td className="sy-dtable-action">
                      <Button
                        variant="ghost"
                        intent={engaged ? "go" : "stop"}
                        aria-label={engaged ? `Release ${project.project_id}` : `Hold ${project.project_id}`}
                        disabled={kills.data === undefined || setKill.isPending}
                        onClick={() =>
                          setKill.mutate({
                            scope_type: "project",
                            scope_id: project.project_id,
                            engaged: !engaged,
                          })
                        }
                      >
                        {engaged ? "Release" : "Hold"}
                      </Button>
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </Drawer>
      )}
      {setKill.isError && (
        <ErrorNote>
          that brake was not changed: the {DAEMON_NAME} refused or is not responding
        </ErrorNote>
      )}
    </SettingsSection>
  );
}

/** The info cell of one spend-limit row: "$4.10 of $5.00" over a meter, or spent and no ceiling. */
function SpendCells({ spent, ceiling, what }: { spent: number; ceiling: number | null; what: string }) {
  return (
    <span className="sy-limit-info">
      {ceiling === null ? (
        <span className="sy-limit-none">{formatUsd(spent)} spent · no ceiling</span>
      ) : (
        <>
          <span className="sy-limit-now">
            {formatUsd(spent)} of {formatUsd(ceiling)}
          </span>
          <Meter label={what} value={spent} ceiling={ceiling} tone="quantity" format={formatUsd} head={false} />
        </>
      )}
    </span>
  );
}

function formatUsd(value: number): string {
  return `$${value.toFixed(2)}`;
}

function bySubsystemHealth(
  left: SubsystemReadout,
  right: SubsystemReadout,
): number {
  const rank = (status: SubsystemReadout["status"]): number =>
    status === "down" ? 0 : status === "degraded" ? 1 : 2;
  return rank(left.status) - rank(right.status);
}

/* ------------------------------------------------------------------ budget -- */

const BUDGET_PERIODS: BudgetView["period"][] = ["daily", "weekly", "monthly"];

interface BudgetFormState {
  windowLimit: string;
  period: BudgetView["period"];
  hourlyLimit: string;
  perRunReserve: string;
  timeCost: string;
  relayChainLimit: string;
}

function formFromBudget(budget: BudgetView): BudgetFormState {
  return {
    windowLimit: budget.limit_usd === null ? "" : String(budget.limit_usd),
    period: budget.period,
    hourlyLimit:
      budget.hourly_limit_usd === null ? "" : String(budget.hourly_limit_usd),
    perRunReserve: String(budget.per_run_reserve_usd),
    timeCost: String(budget.time_cost_per_hour_usd),
    relayChainLimit: String(budget.relay_chain_limit_usd),
  };
}

interface QuotaBrakeFormState {
  enabled: boolean;
  fiveHour: string;
  sevenDay: string;
}

function formFromQuotaBrake(quotaBrake: QuotaBrakeView): QuotaBrakeFormState {
  return {
    enabled: quotaBrake.enabled,
    fiveHour: String(quotaBrake.pause_above_percent_5h),
    sevenDay: String(quotaBrake.pause_above_percent_7d),
  };
}

type CeilingResult = { ok: true; value: number | null } | { ok: false };

/**
 * A blank box is `null` — no ceiling — never `0`; a typed `0` is a real
 * ceiling of zero. Anything that is not a finite number is rejected rather
 * than coerced: `Number("abc")` is `NaN` and `Number("Infinity")` is
 * `Infinity`, and `JSON.stringify` writes both of those as `null` — the wire
 * value for "no ceiling" — which would silently remove a spend ceiling.
 */
function parseCeiling(raw: string): CeilingResult {
  const trimmed = raw.trim();
  if (trimmed === "") return { ok: true, value: null };
  const value = Number(trimmed);
  return Number.isFinite(value) ? { ok: true, value } : { ok: false };
}

function parseAmount(raw: string): number {
  const value = Number(raw.trim());
  return Number.isFinite(value) ? value : 0;
}

function parseQuotaPercent(raw: string): number | null {
  const value = Number(raw.trim());
  return Number.isInteger(value) && value >= 1 && value <= 100 ? value : null;
}

/**
 * The budget, editable.
 *
 * `BudgetRequest` is a full replace of six fields — there is no partial
 * update, so every submit sends all six, pre-filled from the last value the
 * daemon confirmed. The form seeds itself from `useBudget()` exactly once
 * (`form === null` guard): the query polls at `POLL.fast`, and re-seeding on
 * every tick would erase whatever a person is in the middle of typing.
 */
function BudgetPanel({ trail }: { trail?: ReactNode }) {
  const budget = useBudget();
  const setBudget = useSetBudget();
  const quotaBrake = useQuotaBrake();
  const setQuotaBrake = useSetQuotaBrake();
  const [form, setForm] = useState<BudgetFormState | null>(null);
  const [badCeilings, setBadCeilings] = useState<string[]>([]);
  const [quotaBrakeForm, setQuotaBrakeForm] = useState<QuotaBrakeFormState | null>(null);
  const [badQuotaBrake, setBadQuotaBrake] = useState(false);

  useEffect(() => {
    if (budget.data !== undefined && form === null) {
      setForm(formFromBudget(budget.data));
    }
  }, [budget.data, form]);

  useEffect(() => {
    if (quotaBrake.data !== undefined && quotaBrakeForm === null) {
      setQuotaBrakeForm(formFromQuotaBrake(quotaBrake.data));
    }
  }, [quotaBrake.data, quotaBrakeForm]);

  // Leaving with an edit that was never saved loses it silently; the browser's own prompt
  // is the only guard a window close or reload offers.
  const budgetDirty =
    form !== null &&
    budget.data !== undefined &&
    JSON.stringify(form) !== JSON.stringify(formFromBudget(budget.data));
  const quotaDirty =
    quotaBrakeForm !== null &&
    quotaBrake.data !== undefined &&
    JSON.stringify(quotaBrakeForm) !== JSON.stringify(formFromQuotaBrake(quotaBrake.data));
  const unsaved = budgetDirty || quotaDirty;
  useEffect(() => {
    if (!unsaved) return;
    const warn = (event: BeforeUnloadEvent) => {
      event.preventDefault();
      event.returnValue = "";
    };
    window.addEventListener("beforeunload", warn);
    return () => window.removeEventListener("beforeunload", warn);
  }, [unsaved]);

  return (
    <>
      {budget.isError && budget.data === undefined && (
        <SystemListError error={budget.error} what="the budget" />
      )}
      {budget.data !== undefined && budget.data.paused && (
        <Notice tone="paused" role="status">
          Autonomous work is currently held: {budget.data.reason}
        </Notice>
      )}
        {form === null && !budget.isError && <LimitsSkeletonSpend />}
        {form !== null && (
          <SettingsSection
            title="Spend limits"
            tip={
              <Tip
                name="About the relay chain limit"
                tip="The relay chain limit is what one chain of conversations handing work to each other may spend."
              />
            }
          >
            <SettingsCard>
            <Rows label="Spend limits">
              <Row className="sy-limit-row sy-unit-usd">
              <Field label="Window limit">
                <input
                  type="text"
                  inputMode="decimal"
                  placeholder="None"
                  value={form.windowLimit}
                  aria-invalid={badCeilings.includes("the window limit") ? true : undefined}
                  aria-describedby={badCeilings.length > 0 ? "sy-budget-error" : undefined}
                  onChange={(event) => {
                    setForm({ ...form, windowLimit: event.target.value });
                    setBadCeilings([]);
                  }}
                />
              </Field>
              {budget.data !== undefined && (
                <SpendCells spent={budget.data.window_spend_usd} ceiling={budget.data.limit_usd} what="Window spend" />
              )}
              </Row>
              <Row className="sy-limit-row">
              <Field label="Period">
                <Select
                  value={form.period}
                  onChange={(event) =>
                    setForm({
                      ...form,
                      period: event.target.value as BudgetView["period"],
                    })
                  }
                >
                  {BUDGET_PERIODS.map((period) => (
                    <option key={period} value={period}>
                      {period.charAt(0).toUpperCase() + period.slice(1)}
                    </option>
                  ))}
                </Select>
              </Field>
              </Row>
              <Row className="sy-limit-row sy-unit-usd">
              <Field label="Hourly limit">
                <input
                  type="text"
                  inputMode="decimal"
                  placeholder="None"
                  value={form.hourlyLimit}
                  aria-invalid={badCeilings.includes("the hourly limit") ? true : undefined}
                  aria-describedby={badCeilings.length > 0 ? "sy-budget-error" : undefined}
                  onChange={(event) => {
                    setForm({ ...form, hourlyLimit: event.target.value });
                    setBadCeilings([]);
                  }}
                />
              </Field>
              {budget.data !== undefined && (
                <SpendCells spent={budget.data.hourly_spend_usd} ceiling={budget.data.hourly_limit_usd} what="Hourly spend" />
              )}
              </Row>
              <Row className="sy-limit-row sy-unit-usd">
              <Field label="Per-run reserve">
                <input
                  type="text"
                  inputMode="decimal"
                  value={form.perRunReserve}
                  onChange={(event) =>
                    setForm({ ...form, perRunReserve: event.target.value })
                  }
                />
              </Field>
              </Row>
              <Row className="sy-limit-row sy-unit-usd">
              <Field label="Time cost per hour">
                <input
                  type="text"
                  inputMode="decimal"
                  value={form.timeCost}
                  onChange={(event) =>
                    setForm({ ...form, timeCost: event.target.value })
                  }
                />
              </Field>
              </Row>
              <Row className="sy-limit-row sy-unit-usd">
              <Field label="Relay chain limit">
                <input
                  type="text"
                  inputMode="decimal"
                  value={form.relayChainLimit}
                  onChange={(event) =>
                    setForm({ ...form, relayChainLimit: event.target.value })
                  }
                />
              </Field>
              </Row>
            </Rows>
            <SaveActions
              foot
              dirty={budgetDirty}
              onDiscard={() => {
                if (budget.data !== undefined) setForm(formFromBudget(budget.data));
                setBadCeilings([]);
              }}
              action={
                <ConfirmButton
                  label="Save budget"
                  confirmLabel="Send these six fields"
                  variant="primary"
                  disabled={setBudget.isPending}
                  onConfirm={() => {
                    const windowLimit = parseCeiling(form.windowLimit);
                    const hourlyLimit = parseCeiling(form.hourlyLimit);
                    const invalid: string[] = [];
                    if (!windowLimit.ok) invalid.push("the window limit");
                    if (!hourlyLimit.ok) invalid.push("the hourly limit");
                    if (!windowLimit.ok || !hourlyLimit.ok) {
                      setBadCeilings(invalid);
                      return;
                    }
                    setBadCeilings([]);
                    const change: BudgetChange = {
                      limit_usd: windowLimit.value,
                      period: form.period,
                      hourly_limit_usd: hourlyLimit.value,
                      per_run_reserve_usd: parseAmount(form.perRunReserve),
                      time_cost_per_hour_usd: parseAmount(form.timeCost),
                      relay_chain_limit_usd: parseAmount(form.relayChainLimit),
                    };
                    setBudget.mutate(change, { onSuccess: () => toastManager.add({ type: "success", title: "Budget saved" }) });
                  }}
                />
              }
            />
            </SettingsCard>
            {badCeilings.length > 0 && (
              <div id="sy-budget-error">
                <ErrorNote>
                  the budget was not sent: {badCeilings.join(" and ")} must be a
                  number, or blank for no ceiling
                </ErrorNote>
              </div>
            )}
            {setBudget.isError && (
              <ErrorNote>
                the budget was not changed: the {DAEMON_NAME} refused or is not responding
              </ErrorNote>
            )}
          </SettingsSection>
        )}
        {quotaBrakeForm !== null && quotaBrake.data !== undefined && (
          <SettingsSection
            title="Quota brake"
            tip={
              <Tip
                name="About the quota brake"
                tip={`When ${quotaBrake.data.provider}'s usage passes either level, new autonomous work waits until the window resets. Only ${quotaBrake.data.provider}'s windows count.`}
              />
            }
          >
            <SettingsCard>
            <Rows label="Quota brake">
              <Row className="sy-limit-row sy-limit-switch">
                <Switch
                  label="Enable quota brake"
                  checked={quotaBrakeForm.enabled}
                  onChange={(next) => {
                    setQuotaBrakeForm({ ...quotaBrakeForm, enabled: next });
                  }}
                />
              </Row>
              <Row className="sy-limit-row sy-unit-pct">
              <Field label="Pause above 5h usage">
                <input
                  type="text"
                  inputMode="numeric"
                  value={quotaBrakeForm.fiveHour}
                  aria-invalid={badQuotaBrake ? true : undefined}
                  aria-describedby={badQuotaBrake ? "sy-quota-error" : undefined}
                  onChange={(event) => {
                    setQuotaBrakeForm({ ...quotaBrakeForm, fiveHour: event.target.value });
                    setBadQuotaBrake(false);
                  }}
                />
              </Field>
              </Row>
              <Row className="sy-limit-row sy-unit-pct">
              <Field label="Pause above 7d usage">
                <input
                  type="text"
                  inputMode="numeric"
                  value={quotaBrakeForm.sevenDay}
                  aria-invalid={badQuotaBrake ? true : undefined}
                  aria-describedby={badQuotaBrake ? "sy-quota-error" : undefined}
                  onChange={(event) => {
                    setQuotaBrakeForm({ ...quotaBrakeForm, sevenDay: event.target.value });
                    setBadQuotaBrake(false);
                  }}
                />
              </Field>
              </Row>
            </Rows>
            <SaveActions
              foot
              dirty={quotaDirty}
              onDiscard={() => {
                setQuotaBrakeForm(formFromQuotaBrake(quotaBrake.data));
                setBadQuotaBrake(false);
              }}
              action={
                <ConfirmButton
                  label="Save quota brake"
                  confirmLabel="Save these three settings"
                  variant="primary"
                  disabled={setQuotaBrake.isPending}
                  onConfirm={() => {
                    const fiveHour = parseQuotaPercent(quotaBrakeForm.fiveHour);
                    const sevenDay = parseQuotaPercent(quotaBrakeForm.sevenDay);
                    if (fiveHour === null || sevenDay === null) {
                      setBadQuotaBrake(true);
                      return;
                    }
                    setBadQuotaBrake(false);
                    setQuotaBrake.mutate(
                      {
                        enabled: quotaBrakeForm.enabled,
                        pause_above_percent_5h: fiveHour,
                        pause_above_percent_7d: sevenDay,
                      },
                      { onSuccess: () => toastManager.add({ type: "success", title: "Quota brake saved" }) },
                    );
                  }}
                />
              }
            />
            </SettingsCard>
            {badQuotaBrake && (
              <div id="sy-quota-error">
                <ErrorNote>the quota brake was not sent: usage must be an integer from 1 to 100</ErrorNote>
              </div>
            )}
            {setQuotaBrake.isError && (
              <ErrorNote>the quota brake was not changed: the {DAEMON_NAME} refused or is not responding</ErrorNote>
            )}
          </SettingsSection>
        )}
        {quotaBrakeForm === null && (form === null ? !budget.isError : !quotaBrake.isError) && <LimitsSkeletonQuota />}
        {trail}
    </>
  );
}

/* ------------------------------------------------------------------ backups -- */

function BackupsView() {
  return (
    <>
      <SpacePanel />
      <BackupsPanel />
      <PiiObservations />
    </>
  );
}

/**
 * What the database and the folders beside it occupy.
 *
 * A folder the daemon could not measure in time arrives as `null` and reads as an em dash with its
 * reason, never as zero. The reclaimable bar is the pages the file keeps after deletes. Giving them
 * back is a button, and only ever a button: nothing here suggests it. It schedules the compaction
 * for the next start, which is why the note beside it says that start takes longer.
 */
function SpacePanel() {
  const storage = useStorage();
  const stageCompaction = useStageCompaction();
  const space = storage.data;

  return (
    <SettingsSection title="Space">
      {storage.isError && space === undefined && (
        <SystemListError error={storage.error} what="the space readout" />
      )}
      {!storage.isError && space === undefined && (
        <Skeleton label="Reading the space used" variant="cards" count={1} height="13rem" />
      )}
      {space !== undefined && (
        <SettingsCard>
          <Facts
            items={[
              {
                label: "Database",
                value: formatBytes(space.db_bytes),
                detail: `${formatBytes(space.wal_bytes)} write-ahead log`,
              },
              sizeFact("Backups", space.backups_bytes),
              sizeFact("Files", space.files_bytes),
              sizeFact("Logs", space.logs_bytes),
            ]}
          />
          <Rows label="Space">
            <Row>
              <div className="sy-prefrow">
                <div className="sy-space-meter">
                  <Meter
                    label="Reclaimable"
                    value={space.reclaimable_bytes}
                    ceiling={space.db_bytes}
                    tone="quantity"
                    format={formatBytes}
                  />
                </div>
                <div className="sy-prefrow-control">
                  {!space.compaction_pending && space.reclaimable_bytes > 0 && (
                    <Tip
                      name="About compaction"
                      persist
                      tip={
                        <>
                          Gives back about {formatBytes(space.reclaimable_bytes)}. The next start takes
                          longer while the file is rewritten. A safety copy of about{" "}
                          {formatBytes(Math.max(space.db_bytes - space.reclaimable_bytes, 0))} stays in
                          backups/ until the next compaction.
                        </>
                      }
                    />
                  )}
                  {space.compaction_pending ? (
                    <span className="st-value" role="status">
                      Compaction is scheduled
                      <Tip
                        name="About the scheduled compaction"
                        tip={`The ${DAEMON_NAME} rewrites the database when it next starts, and that start takes longer.`}
                      />
                    </span>
                  ) : (
                    <ConfirmButton
                      label="Compact on next start"
                      confirmLabel="Compact when it next starts"
                      sayAs={`Rewrite the database on the next start to give back ${formatBytes(space.reclaimable_bytes)}`}
                      variant="ghost"
                      disabled={stageCompaction.isPending}
                      unavailable={space.reclaimable_bytes === 0}
                      describedBy={space.reclaimable_bytes === 0 ? "space-compact-note" : undefined}
                      onConfirm={() => stageCompaction.mutate()}
                    />
                  )}
                </div>
              </div>
              {!space.compaction_pending && space.reclaimable_bytes === 0 && (
                <span className="st-quiet" id="space-compact-note">
                  Nothing to give back: the database has no free pages.
                </span>
              )}
              {stageCompaction.isError && <CompactionError error={stageCompaction.error} />}
            </Row>
            <SettingsRow label="Last automatic backup">
              <span className="st-value">
                {space.auto_backup_last === null ? "None yet" : <RelativeTime at={space.auto_backup_last} />}
              </span>
            </SettingsRow>
            {space.loose_bytes > 0 && (
              <SettingsRow label="Old database copies">
                <span className="st-value">{formatBytes(space.loose_bytes)}</span>
              </SettingsRow>
            )}
          </Rows>
        </SettingsCard>
      )}
    </SettingsSection>
  );
}

/** One folder's size; a folder that was not measured in time says so, never zero. */
function sizeFact(label: string, bytes: number | null): Fact {
  return bytes === null
    ? { label, value: "—", detail: "not measured in time" }
    : { label, value: formatBytes(bytes) };
}

function CompactionError({ error }: { error: unknown }) {
  if (isApiRefusal(error)) {
    return (
      <RefusalNote
        refusal={error}
        sentences={{
          conflict: "a restore is pending: compact after it has been applied",
        }}
      />
    );
  }
  return (
    <ErrorNote>
      the compaction could not be scheduled: the {DAEMON_NAME} is not responding
    </ErrorNote>
  );
}

/**
 * When a snapshot was taken, read back out of its name.
 *
 * `backup.rs` names every snapshot `[auto-]nucleos-<UTC stamp>-<seq>.db`, and that stamp is the only
 * time the listing carries. A name that does not fit the pattern answers `null` and the row
 * shows the name alone, rather than a date this page made up.
 */
export function takenAt(name: string): string | null {
  const match = /^(?:auto-)?nucleos-(\d{4})(\d{2})(\d{2})T(\d{2})(\d{2})(\d{2})/.exec(name);
  if (match === null) return null;
  const [, year, month, day, hour, minute, second] = match;
  return `${year}-${month}-${day}T${hour}:${minute}:${second}Z`;
}

/**
 * Snapshots, taking one, and staging a restore.
 *
 * Restoring changes nothing immediately: the daemon only stages the swap, and
 * `StagedRestore.applies` is its own sentence about when the swap actually
 * happens (its next start) — rendered verbatim rather than paraphrased.
 */
function BackupsPanel() {
  const backups = useBackups();
  const takeBackup = useTakeBackup();
  const noBackups = backups.data !== undefined && backups.data.length === 0;
  const total = backups.data?.reduce((sum, backup) => sum + backup.size_bytes, 0) ?? 0;

  return (
    <SettingsSection
      title="Backups"
      tip={
        noBackups ? undefined : (
          <PanelNote>
            Staging a restore changes nothing yet: the swap happens the next time the {DAEMON_NAME} starts.
          </PanelNote>
        )
      }
      meta={
        backups.data === undefined || noBackups
          ? undefined
          : `${plural(backups.data.length, "snapshot")} · ${formatBytes(total)}`
      }
      aside={
        <Button variant="ghost" disabled={takeBackup.isPending} onClick={() => takeBackup.mutate()}>
          {takeBackup.isPending ? "Taking a backup…" : "Take a backup now"}
        </Button>
      }
    >
      {takeBackup.isError && (
        <ErrorNote>
          the backup was not taken: the {DAEMON_NAME} refused or is not responding
        </ErrorNote>
      )}
      {backups.isError && backups.data === undefined && (
        <SystemListError error={backups.error} what="the backups" />
      )}
      {!backups.isError && backups.data === undefined && (
        <BackupRowsSkeleton label="Reading the backups" />
      )}
      {backups.data !== undefined && (
        <SettingsCard>
          {noBackups ? (
            <p className="st-card-note st-quiet">No backup taken yet</p>
          ) : (
            <Rows label="Backups">
              {backups.data.map((backup) => (
                <BackupRow key={backup.name} backup={backup} />
              ))}
            </Rows>
          )}
        </SettingsCard>
      )}
    </SettingsSection>
  );
}

function BackupRow({ backup }: { backup: BackupInfo }) {
  const stageRestore = useStageRestore();
  const at = takenAt(backup.name);

  return (
    <Row className="sy-backup-row">
      <div className="sy-backup-what">
        <span className="sy-backup-when">
          {at === null ? "—" : <RelativeTime at={at} />}
          {backup.kind === "auto" && <span className="sy-backup-kind">automatic</span>}
        </span>
        {/* What the daemon calls it, faint: the line above is the same fact made readable. */}
        <span className="sy-backup-name" title={backup.name}>
          <span>{backup.name}</span>
          <span> · migration {backup.migration_version === null ? "unknown" : backup.migration_version}</span>
        </span>
      </div>
      <span className="sy-backup-meta">{formatBytes(backup.size_bytes)}</span>
      <div className="sy-backup-action">
        <ConfirmButton
          label="Stage a restore"
          confirmLabel="Restore on next start"
          variant="quiet"
          disabled={stageRestore.isPending}
          onConfirm={() => stageRestore.mutate(backup.name)}
        />
      </div>
      {stageRestore.isSuccess && stageRestore.data !== undefined && (
        <Notice tone="info" role="status">
          Nothing has changed yet: {stageRestore.data.applies}
        </Notice>
      )}
      {stageRestore.isError && (
        <div className="sy-backup-error">
          <RestoreError error={stageRestore.error} />
        </div>
      )}
    </Row>
  );
}

function RestoreError({ error }: { error: unknown }) {
  if (isApiRefusal(error)) {
    return (
      <RefusalNote
        refusal={error}
        sentences={{
          conflict:
            "a restore is already staged, or that snapshot name is taken: only one can be pending",
          not_found: "that snapshot is no longer there",
          unprocessable: `the ${DAEMON_NAME} could not verify that snapshot`,
          bad_request: `that snapshot name is not one the ${DAEMON_NAME} will accept`,
        }}
      />
    );
  }
  return (
    <ErrorNote>
      the restore could not be staged: the {DAEMON_NAME} is not responding
    </ErrorNote>
  );
}

/* -------------------------------------------------------------------- pii -- */

/**
 * The PII tally: how many observations of each class, by column.
 *
 * An empty tally reads as "nothing recorded" — not the same claim as the
 * sweep never having run, which this data does not support making.
 */
function PiiObservations() {
  const pii = usePiiTally();

  return (
    <SettingsSection title="PII observations">
      {pii.isError && pii.data === undefined && <SystemListError error={pii.error} what="the PII tally" />}
      {!pii.isError && pii.data === undefined && <PiiTableSkeleton label="Reading the PII tally" />}
      {pii.data !== undefined && pii.data.length === 0 && (
        <SettingsCard><p className="st-card-note st-quiet">Nothing recorded</p></SettingsCard>
      )}
      {pii.data !== undefined && pii.data.length > 0 && (
        <SettingsCard>
        <Table label="PII observations">
          <thead>
            <tr>
              <Th>Column</Th>
              <Th>Class</Th>
              <Th num>Count</Th>
            </tr>
          </thead>
          <tbody>
            {pii.data.map((row) => (
              <PiiTallyRowView key={`${row.column}-${row.class}`} row={row} />
            ))}
          </tbody>
        </Table>
        </SettingsCard>
      )}
    </SettingsSection>
  );
}

function PiiTallyRowView({ row }: { row: PiiTallyRow }) {
  return (
    <tr>
      <Td>{row.column}</Td>
      <Td>{row.class}</Td>
      <Td num>{row.count}</Td>
    </tr>
  );
}

/* ------------------------------------------------------------------ tokens -- */

const TOKEN_LEVELS: ApiTokenLevel[] = ["read-only", "run-creating", "admin"];

/** What each level allows, said beside the choice and not only in a paragraph above it. */
const TOKEN_LEVEL_HINT: Record<ApiTokenLevel, string> = {
  "read-only": "reads most things, not the budget or the kill switch.",
  "run-creating": "can also start work.",
  admin: "can do everything.",
};

function TokensView() {
  return (
    <>
      <TokensPanel />
      <RemoteDevices />
    </>
  );
}

/**
 * Mint and revoke API tokens.
 *
 * A minted token's secret lives in this panel's own state, not in the query
 * cache — `useMintToken`'s answer is the only place the value exists, and
 * writing it into the cache would dress a value that can never be refetched
 * as one that could be. `CopyOnce` renders it; `onDismiss` is the whole
 * lifecycle of that state.
 */
function TokensPanel() {
  const tokens = useApiTokens();
  const mintToken = useMintToken();
  const [name, setName] = useState("");
  const [level, setLevel] = useState<ApiTokenLevel>("read-only");
  const [minted, setMinted] = useState<CreatedApiToken | null>(null);
  // An admin token is everything, so the first press only asks; the second mints.
  const [adminAsked, setAdminAsked] = useState(false);

  function handleMint() {
    const trimmed = name.trim();
    if (trimmed === "") return;
    if (level === "admin" && !adminAsked) {
      setAdminAsked(true);
      return;
    }
    setAdminAsked(false);
    mintToken.mutate(
      { name: trimmed, level },
      {
        onSuccess: (created) => {
          setMinted(created);
          setName("");
          setLevel("read-only");
        },
      },
    );
  }

  return (
    <SettingsSection
      title="API tokens"
      tip={
        <span id="sy-token-hint" className="st-tip-slot">
          <Tip
            name="About token names and levels"
            persist
            tip={`1–64 characters: letters, digits, hyphen or underscore. The ${level} level ${TOKEN_LEVEL_HINT[level]} A read-only token cannot read the budget or the kill switch, since both sit outside its read allowlist.`}
          />
        </span>
      }
    >
      {minted !== null && (
        <CopyOnce
          value={minted.token}
          label={`the new token for ${minted.name}`}
          onDismiss={() => setMinted(null)}
        />
      )}

      <SettingsCard>
      {/* One line: name, level, mint. Enter in the name box mints, the way a one-field form
          is expected to. */}
      <form
        className="sy-mint-form"
        onSubmit={(event) => {
          event.preventDefault();
          if (!mintToken.isPending) handleMint();
        }}
      >
        <Field label="Name">
          <input
            type="text"
            placeholder="e.g. ci-runner"
            maxLength={64}
            aria-describedby="sy-token-hint"
            value={name}
            onChange={(event) => {
              setName(event.target.value);
              setAdminAsked(false);
            }}
          />
        </Field>
        <Field label="Level">
          <Select
            value={level}
            onChange={(event) => {
              setLevel(event.target.value as ApiTokenLevel);
              setAdminAsked(false);
            }}
          >
            {TOKEN_LEVELS.map((candidate) => (
              <option key={candidate} value={candidate}>
                {levelName(candidate)}
              </option>
            ))}
          </Select>
        </Field>
        <Button
          type="submit"
          variant="ghost"
          disabled={mintToken.isPending || name.trim() === ""}
        >
          {adminAsked ? "Mint an admin token" : "Mint token"}
        </Button>
      </form>
      {adminAsked && (
        <div className="st-card-note">
        <Notice tone="paused" role="status">
          An admin token can do everything this machine can, including the budget and the kill
          switch. Press the button again to mint it, or pick another level.
        </Notice>
        </div>
      )}
      {mintToken.isError && <div className="st-card-note"><MintError error={mintToken.error} /></div>}

      {tokens.isError && tokens.data === undefined && (
        <div className="st-card-note"><SystemListError error={tokens.error} what="the API tokens" /></div>
      )}
      {!tokens.isError && tokens.data === undefined && (
        <TokenRowsSkeleton label="Reading the tokens" count={4} />
      )}
      {tokens.data !== undefined && tokens.data.length === 0 && (
        <p className="st-card-note st-quiet">No token minted</p>
      )}
      {tokens.data !== undefined && tokens.data.length > 0 && (
        <div className="sy-list-scroll" tabIndex={0}>
          <Rows label="API tokens">
            {tokens.data.map((token) => (
              <TokenRow key={token.name} token={token} />
            ))}
          </Rows>
        </div>
      )}
      </SettingsCard>
    </SettingsSection>
  );
}

function MintError({ error }: { error: unknown }) {
  if (isApiRefusal(error)) {
    return (
      <RefusalNote
        refusal={error}
        sentences={{
          bad_request:
            "a token name is 1–64 characters, letters, digits, hyphen or underscore",
          conflict: "there is already a token with that name",
        }}
      />
    );
  }
  return (
    <ErrorNote>the token was not minted: the {DAEMON_NAME} is not responding</ErrorNote>
  );
}

/** One row, with its own `useRevokeToken` instance — each row's pending/error state is its own. */
function TokenRow({ token }: { token: ApiTokenSummary }) {
  const revokeToken = useRevokeToken();

  return (
    <Row className="sy-token-row">
      <span className="sy-token-name" title={token.name}>
        {token.name}
      </span>
      <span className="sy-token-meta">{levelName(token.level)}</span>
      <span className="sy-token-meta">
        minted <RelativeTime at={token.created_at} />
      </span>
      <div className="sy-token-action">
        <ConfirmButton
          label="Revoke"
          /* The row names the token; the armed label only has to say the verb is final.
             With the name in it, every row's button was a different width and the
             columns before it could not line up. */
          confirmLabel="Really revoke"
          sayAs={`Revoke ${token.name}`}
          variant="danger"
          disabled={revokeToken.isPending}
          onConfirm={() => revokeToken.mutate(token.name)}
        />
      </div>
      {revokeToken.isError && (
        <div className="sy-token-error">
          <RevokeError error={revokeToken.error} />
        </div>
      )}
    </Row>
  );
}

function RevokeError({ error }: { error: unknown }) {
  if (isApiRefusal(error)) {
    return (
      <RefusalNote
        refusal={error}
        sentences={{ not_found: "that token is already gone" }}
      />
    );
  }
  return (
    <ErrorNote>
      that token was not revoked: the {DAEMON_NAME} is not responding
    </ErrorNote>
  );
}

/* ------------------------------------------------------------------- config -- */

/**
 * The pillars Email, Voice and Calendar beside the channels: their states come from the daemon's
 * parsed, running view (`armed` is computed there and stays read-only), and the values are the machine
 * settings document, edited in place. A saved change applies when the daemon restarts.
 */
const RUNNING_CONFIGS: ChannelConfigEntry[] = [
  { id: "email", label: "Email", mark: <EmailMark />, detail: <EmailConfigDetail /> },
  { id: "voice", label: "Voice", mark: <VoiceMark />, detail: <VoiceConfigDetail /> },
  { id: "calendar", label: "Calendar", detail: <CalendarConfigDetail /> },
];

/** The list's reading of the mailbox: only what keeps it from working, and nothing until it is read. */
function EmailMark() {
  const email = useEmailConfig();
  if (email.data === undefined || email.data.armed) return null;
  return <span className="st-nav-mark">{email.data.enabled ? "Unarmed" : "Disabled"}</span>;
}

function VoiceMark() {
  const voice = useVoiceConfig();
  if (voice.data === undefined || voice.data.armed) return null;
  return <span className="st-nav-mark">Unarmed</span>;
}

/** The header's two mailbox badges: `enabled` and `armed` are separate facts (see `EmailConfigDetail`). */
function EmailHeaderBadges() {
  const email = useEmailConfig();
  if (email.data === undefined) return null;
  return (
    <>
      <StateBadge domain="setting" state={email.data.enabled ? "enabled" : "disabled"} />
      <StateBadge domain="setting" state={email.data.armed ? "armed" : "unarmed"} />
    </>
  );
}

/**
 * A running configuration: its machine document, drawn as in System > Machine. The form is the only
 * place the values are edited: the badges come from the daemon's parsed reading, the fields from the
 * file on disk, which is what a save writes.
 */
function ConfigDetail({
  name,
  title,
  state,
  notice,
  groups,
}: {
  name: string;
  title: string;
  state?: ReactNode;
  /** A read error or a standing note, above the form. */
  notice?: ReactNode;
  groups: readonly SettingsGroup[];
}) {
  return (
    <section className="st-document">
      <SettingsForm
        scope="machine"
        name={name}
        layout="list"
        heading={title}
        state={state}
        note={notice}
        groups={groups}
        takesEffect="restart"
      />
    </section>
  );
}

/**
 * `enabled` and `armed` are two separate badges on purpose — the daemon's own comment says an
 * enabled-but-unarmed mailbox is a real state: the pillar keeps its retention either way, and triage
 * can be held while mail keeps arriving. `local_triage_disabled` is a reason string when local triage
 * was configured and could not be trusted; `null` means nothing is wrong, not that it is off.
 */
function EmailConfigDetail() {
  const email = useEmailConfig();
  const secrets = useMachineSecrets();
  const config = email.data;
  const own = (secrets.data?.secrets ?? []).filter((secret) => secret.area === "email");
  const mailbox = config?.mailbox;
  const cursor = useMailCursor(mailbox ?? "", { enabled: mailbox !== undefined && mailbox !== "" });
  const sync = cursor.data;
  return (
    <ConfigDetail
      name="email"
      title="Email"
      state={<EmailHeaderBadges />}
      notice={
        config === undefined && email.isError ? (
          <SystemListError error={email.error} what="the e-mail configuration" />
        ) : (
          config?.local_triage_disabled != null && (
            <Callout tone="pending">Local triage disabled: {config.local_triage_disabled}</Callout>
          )
        )
      }
      groups={[
        {
          title: "Account",
          fields: ["host", "username", "mailbox", "sent_mailbox"],
          // Not part of the document: the password, and how far the fetcher has read.
          extra: (
            <>
              {own.map((secret) => (
                <SecretControl key={secret.key} secret={secret} compact />
              ))}
              {sync != null && (
                <SettingsRow
                  label="Sync position"
                  tip={<Tip name="About the sync position" tip="Where the fetcher has read up to in the named mailbox." />}
                >
                  <span className="st-value">
                    UID {sync.last_uid} · validity {sync.uidvalidity}
                  </span>
                </SettingsRow>
              )}
            </>
          ),
        },
        {
          title: "Behaviour",
          fields: ["enabled", "poll_interval_secs", "digest_hour_utc", "retain_bodies_days", "notify_classes"],
        },
      ]}
    />
  );
}

function VoiceStateBadge() {
  const voice = useVoiceConfig();
  if (voice.data === undefined) return null;
  return <StateBadge domain="setting" state={voice.data.armed ? "armed" : "unarmed"} />;
}

function VoiceConfigDetail() {
  const voice = useVoiceConfig();
  const config = voice.data;
  return (
    <ConfigDetail
      name="voice"
      title="Voice"
      state={<VoiceStateBadge />}
      notice={
        config === undefined && voice.isError ? (
          <SystemListError error={voice.error} what="the voice configuration" />
        ) : null
      }
      groups={[
        { title: "Hotkeys", fields: ["hotkey", "memo_hotkey", "conversation_hotkey", "capture_hotkey"] },
        { title: "Cleanup", fields: ["cleanup_model", "cleanup_prompt", "hints"] },
        { title: "Limits", fields: ["retain_dictations_days", "max_capture_seconds", "max_body_bytes"] },
      ]}
    />
  );
}

function CalendarConfigDetail() {
  const calendar = useCalendarConfig();
  const config = calendar.data;
  return (
    <ConfigDetail
      name="calendar"
      title="Calendar"
      notice={
        calendar.isError && config === undefined ? (
          <SystemListError error={calendar.error} what="the calendar configuration" />
        ) : null
      }
      groups={[
        { title: "Timezone", fields: ["default_tz", "working_weekdays"] },
        { title: "Working hours", fields: ["working_hours_start", "working_hours_end"] },
      ]}
    />
  );
}

/* ------------------------------------------------------------------- shared -- */

/**
 * A panel's own prose — in front of a list that has something in it, one click
 * behind the line when it has not.
 *
 * The sentences are the same either way; only where a reader meets them changes.
 * Above a populated list the note is what somebody needs *before* pressing a
 * button (a brake holds what a project would start rather than stopping what it
 * is doing; staging a restore changes nothing until the núcleo restarts). Above
 * an empty one it is kept behind the disclosure, because "no project is
 * registered" alone reads as a list that failed to load.
 *
 * Not every note belongs behind one: `TokensPanel`'s explains the mint form above
 * it, and an empty list is exactly when somebody needs the three levels spelled out.
 */
/**
 * A `Callout` with the rhythm of the panel prose around it: `Callout` takes no `className`, and
 * a panel body has no gap of its own, so the wrapper carries the space under the notice.
 */
function Notice({
  tone,
  role,
  children,
}: {
  tone: ComponentProps<typeof Callout>["tone"];
  role?: "status" | "alert";
  children: ReactNode;
}) {
  return (
    <div className="sy-notice">
      <Callout tone={tone} role={role}>
        {children}
      </Callout>
    </div>
  );
}

function PanelNote({ children }: { children: ReactNode }) {
  return <Tip name="About restoring" tip={children} />;
}

/**
 * A failed read with nothing to show. The words go to a toast; the footprint stays, as a quiet
 * placeholder of the height the skeleton had, so the section neither collapses nor jumps.
 */
function SystemListError({ error, what }: { error: unknown; what: string }) {
  return (
    <>
      {isApiRefusal(error) ? (
        <RefusalNote refusal={error} />
      ) : (
        <ErrorNote>
          the {DAEMON_NAME} is not responding: nothing is known about {what}
        </ErrorNote>
      )}
      <div className="ui-error-placeholder sy-list-error" aria-label={`${what}: unavailable`}>
        —
      </div>
    </>
  );
}

/** One ruled row of the loaded Limits form: a label bar and a control bar on its tracks. */
function LimitsSkeletonRow() {
  return (
    <Row className="sy-limit-row sy-skel-row">
      <span className="ui-skeleton-bar sy-skel-label" />
      <span className="ui-skeleton-bar sy-skel-control" />
    </Row>
  );
}

/** A Limits section with its real title and bars in the row slots, while its data is read. */
function LimitsSkeletonPanel({ title, rows }: { title: string; rows: number }) {
  return (
    <SettingsSection title={title}>
      <div aria-hidden="true">
        <Rows label={title}>
          {Array.from({ length: rows }, (_, index) => (
            <LimitsSkeletonRow key={index} />
          ))}
        </Rows>
      </div>
    </SettingsSection>
  );
}

/** Spend limits, while the budget is read. */
function LimitsSkeletonSpend() {
  return (
    <>
      <span className="sr-only" role="status">Reading the budget</span>
      <LimitsSkeletonPanel title="Spend limits" rows={6} />
    </>
  );
}

/** Quota brake, while the brake is read. */
function LimitsSkeletonQuota() {
  return (
    <>
      <span className="sr-only" role="status">Reading the quota brake</span>
      <LimitsSkeletonPanel title="Quota brake" rows={3} />
    </>
  );
}
