import { Fragment, useId, useState, type ReactNode } from "react";
import { ChannelCard } from "../channels/ChannelCard";
import { useChannels, type ChannelState, type RoutingState } from "../data/channels";
import { isApiRefusal } from "../data/client";
import { DAEMON_NAME } from "../copy";
import { ErrorNote, Quiet, RefusalNote, Skeleton, Tip } from "../ui";
import { SlideMark } from "../ui/SlideMark";
import "./settings.css";

/** One sentence per routing problem; `ok` has none, so nothing is drawn for it. */
const ROUTING: Record<Exclude<RoutingState, "ok">, string> = {
  no_primary: "There is no primary channel: notifications have nowhere to be sent by default, so a parked question or a long turn shows only in the app.",
  primary_not_configured: "The primary channel is not configured yet: finish its setup first.",
  primary_without_home: "The primary channel has no home conversation: pair it or pick a home.",
};

/**
 * A running configuration listed beside the channels (Email, Voice, Calendar): the page that owns
 * the readout hands over its row's mark and its detail, so this view never reads them itself.
 */
export interface ChannelConfigEntry {
  id: string;
  label: string;
  /** What the row shows after the name, when something keeps it from working. */
  mark?: ReactNode;
  detail: ReactNode;
}

/** One selectable line of the list, whichever kind of entry it stands for. */
interface ListEntry {
  id: string;
  label: string;
  mark: ReactNode;
}

/** The row's word: a state that is not the normal one, else whether it is the primary. */
function channelMark(state: ChannelState, primary: boolean): ReactNode {
  if (state !== "online") {
    return <span className="st-nav-mark st-nav-mark-missing">{STATE_WORD[state]}</span>;
  }
  return primary ? <span className="st-nav-mark">Primary</span> : null;
}

const STATE_WORD: Record<Exclude<ChannelState, "online">, string> = {
  not_configured: "Not set up",
  starting: "Starting",
  offline: "Offline",
  incompatible: "Incompatible",
};

/**
 * System > Channels: a strip of every channel and running configuration, and the selected one's detail
 * under it. The routing warning sits behind a tip at the strip's end.
 */
export function ChannelsView({ configs = [] }: { configs?: ChannelConfigEntry[] }) {
  const channels = useChannels();
  const [picked, setPicked] = useState<string | null>(null);
  const markId = useId();

  if (!channels.isError && !channels.data) {
    return (
      <Skeleton label="Reading the channels" lines={10} />
    );
  }

  // A failed read of the channels does not take the running configurations with it: they come from
  // other routes, so the note stands above whatever else can still be shown.
  let note: ReactNode = null;
  if (channels.isError) {
    note = isApiRefusal(channels.error) ? (
      <RefusalNote refusal={channels.error} />
    ) : (
      <ErrorNote onRetry={() => void channels.refetch()}>
        the {DAEMON_NAME} is not responding: nothing is known about the channels
      </ErrorNote>
    );
  }
  const routing = channels.data?.routing ?? { state: "ok" as const };
  const primary = channels.data?.primary ?? null;
  const list = channels.data?.channels ?? [];
  const entries: ListEntry[] = [
    ...list.map((channel) => ({
      id: channel.id,
      label: channel.label,
      mark: channelMark(channel.state, channel.id === primary),
    })),
    ...configs.map((config) => ({ id: config.id, label: config.label, mark: config.mark })),
  ];
  if (entries.length === 0) return note ?? <Quiet says="no channel adapters are built into this daemon" />;

  // The choice survives a refetch; a choice that no longer exists falls back to the default.
  const fallback = entries.find((entry) => entry.id === primary) ?? entries[0]!;
  const selected = entries.find((entry) => entry.id === picked) ?? fallback;
  const channel = list.find((c) => c.id === selected.id);
  const config = configs.find((c) => c.id === selected.id);

  const items = (group: readonly { id: string }[]) =>
    entries
      .filter((entry) => group.some((member) => member.id === entry.id))
      .map((entry) => (
        <li key={entry.id}>
          <button
            type="button"
            className="ui-tab ch-pick"
            aria-current={entry.id === selected.id ? "true" : undefined}
            data-state={entry.id === selected.id ? "active" : "inactive"}
            onClick={() => setPicked(entry.id)}
          >
            <span>{entry.label}</span>
            {entry.mark}
            {entry.id === selected.id ? <SlideMark layoutId={markId} kind="rule" /> : null}
          </button>
        </li>
      ));

  return (
    <>
      <nav className="ui-tab-list ch-strip" aria-label="Channel list">
        {list.length > 0 && <ul aria-label="Messaging">{items(list)}</ul>}
        {configs.length > 0 && <ul aria-label="Inputs">{items(configs)}</ul>}
        {routing.state !== "ok" ? <Tip name="Routing problem" persist tip={ROUTING[routing.state]} /> : null}
      </nav>
      {note}
      {channel !== undefined ? (
        <ChannelCard key={channel.id} channel={channel} primary={primary} />
      ) : config !== undefined ? (
        <Fragment key={config.id}>{config.detail}</Fragment>
      ) : null}
    </>
  );
}
