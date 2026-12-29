import { Quiet, Rows, SettingsSection, Skeleton, Switch, Tip } from "../ui";
import { PrefRow } from "./PrefRow";
import { useHiddenProviders } from "../app/notch-providers";
import { useQuota } from "../data/quota";
import { fieldLabel } from "../settings/schema";

/**
 * Which subscriptions the quota notch draws, one switch each, beside the quota brake.
 *
 * The list is what the sidecar reports plus whatever is hidden, so a provider hidden once can be
 * brought back even on a day the sidecar did not report it. A subscription never signed in on this
 * machine is not in it at all: the sidecar leaves those out before they reach here.
 *
 * Saved on the click, with no confirm: it is a preference of this screen, nothing goes to the
 * daemon, and undoing it is the same click.
 */
export function NotchProviders() {
  const quota = useQuota();
  const [hidden, setShown] = useHiddenProviders();
  const reported = (quota.data?.providers ?? []).map((item) => item.provider);
  const names = [...reported, ...hidden.filter((name) => !reported.includes(name))];

  return (
    <SettingsSection
      title="Quota notch"
      tip={
        <Tip
          name="About the quota notch"
          tip="A preference of this screen only: it is kept in this browser, not on the background service, and does not follow you to another machine. Each switch decides whether the notch at the top of the window draws that subscription. Saved as you switch; only what the notch draws changes, the quota brake is not affected."
        />
      }
    >
      {quota.isPending && names.length === 0 ? (
        <Skeleton label="Reading the subscriptions" />
      ) : names.length === 0 ? (
        <Quiet says="No subscription read">
          No subscription has been read on this machine yet. Sign in to one and it will appear here.
        </Quiet>
      ) : (
        <Rows label="Subscriptions">
          {names.map((name) => (
            <PrefRow key={name} label={fieldLabel(name)}>
              <Switch
                label={fieldLabel(name)}
                labelHidden
                checked={!hidden.includes(name)}
                onChange={(next) => setShown(name, next)}
              />
            </PrefRow>
          ))}
        </Rows>
      )}
    </SettingsSection>
  );
}
