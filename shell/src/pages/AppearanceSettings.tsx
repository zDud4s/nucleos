import { Rows, Segmented, SettingsSection, Tip } from "../ui";
import { PrefRow } from "./PrefRow";
import { useTheme, type ThemeChoice } from "../app/theme";

const OPTIONS: { value: ThemeChoice; label: string }[] = [
  { value: "system", label: "System" },
  { value: "light", label: "Light" },
  { value: "dark", label: "Dark" },
];

/** The colour theme, saved on the click: a preference of this machine, nothing goes to the daemon. */
export function AppearanceSettings() {
  const [theme, setTheme] = useTheme();
  return (
    <SettingsSection
      title="Appearance"
      tip={
        <Tip
          name="About the theme"
          tip="System follows the operating system's light or dark setting and changes with it. Kept in this browser, not on the background service."
        />
      }
    >
      <Rows label="Appearance">
        <PrefRow label="Theme">
          <Segmented label="Theme" value={theme} options={OPTIONS} onChange={setTheme} />
        </PrefRow>
      </Rows>
    </SettingsSection>
  );
}
