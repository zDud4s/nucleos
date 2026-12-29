import { useQueryClient } from "@tanstack/react-query";
import {
  useChannelTopics,
  useRecreateTopic,
  type Channel,
  type ChannelTopic,
  type ChannelTopics,
  type TopicCategory,
} from "../data/channels";
import { isApiRefusal } from "../data/client";
import { keys } from "../data/keys";
import { useSettingDoc, useWriteSetting } from "../data/settings";
import { Button, ErrorNote, RefusalNote, SettingsRow, StateBadge, Switch, Tip } from "../ui";
import { ChannelGroup } from "./ChannelDetail";
import "./topics.css";

const NAME: Record<TopicCategory, string> = {
  trabalho: "Work",
  verificacao: "Verification",
  limpeza: "Cleanup",
  falhas: "Failures",
  outros: "Other",
};

const REASON: Record<NonNullable<ChannelTopic["reason"]>, string> = {
  not_forum: "Not a forum",
  no_rights: "No rights",
  deleted: "Deleted",
};

/** One topic per category of a channel that has forum topics; nothing at all for one that has not. */
export function TopicsPanel({ channel }: { channel: Channel }) {
  const topics = useChannelTopics(channel.id);
  if (topics.data?.supported !== true) return null;
  return <Topics channel={channel} readout={topics.data} />;
}

function Failure({ error, fallback }: { error: unknown; fallback: string }) {
  return isApiRefusal(error) ? <RefusalNote refusal={error} /> : <ErrorNote>{fallback}</ErrorNote>;
}

function Topics({ channel, readout }: { channel: Channel; readout: ChannelTopics }) {
  const queryClient = useQueryClient();
  const recreate = useRecreateTopic(channel.id);
  const doc = useSettingDoc("machine", channel.settings_area);
  const write = useWriteSetting("machine", channel.settings_area);

  const setAuto = (checked: boolean) => {
    if (doc.data === undefined) return;
    const body = { ...((doc.data.body ?? {}) as Record<string, unknown>), topics_auto: checked };
    write.mutate(
      { body, version: doc.data.version },
      { onSettled: () => void queryClient.invalidateQueries({ queryKey: keys.channels.topics(channel.id) }) },
    );
  };

  return (
    <ChannelGroup title="Topics">
      <SettingsRow label="Auto topics">
        <Switch
          label="Auto topics"
          labelHidden
          checked={readout.topics_auto}
          disabled={doc.data === undefined || doc.isFetching || write.isPending}
          onChange={setAuto}
        />
      </SettingsRow>
      {write.error ? (
        <div className="chd-note"><Failure error={write.error} fallback="Could not change auto topics" /></div>
      ) : null}
      <ul className="topics-rows">
        {readout.topics.map(({ category, state, reason }) => (
          <li key={category} className="topics-row" aria-label={NAME[category]}>
            <span className="topics-name">
              {NAME[category]}
              {reason === null ? null : <Tip name={`About ${NAME[category]}`} persist tip={REASON[reason]} />}
            </span>
            <StateBadge domain="channel_topic" state={state} />
            <span>
              <Button variant="quiet" disabled={recreate.isPending} onClick={() => recreate.mutate(category)}>
                Recreate
              </Button>
            </span>
          </li>
        ))}
      </ul>
      {recreate.error ? (
        <div className="chd-note"><Failure error={recreate.error} fallback="Could not recreate the topic" /></div>
      ) : null}
    </ChannelGroup>
  );
}
