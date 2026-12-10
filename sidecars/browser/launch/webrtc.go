// §spec pilar-de-browser

package launch

import (
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"

	"nucleosbrowser/browser"
)

// WebRTC egress (UDP to a page-chosen address) is closed by a profile preference.
//
// # What does not work
//
// CSP `webrtc 'block'` (ignored), --disable-webrtc, --disable-features=WebRtc,
// --disable-blink-features=RTCPeerConnection, deleting the global on every new document, and
// --force-webrtc-ip-handling-policy=disable_non_proxied_udp all still leak. No command line closes
// this. `WebRtcIPHandlingPolicy` as an ENTERPRISE POLICY needs an elevated shell
// (`HKCU\SOFTWARE\Policies` grants write to SYSTEM and Administrators only), and a containment that
// depends on the owner having run something as admin is off on most machines while saying it is on.
//
// # What does work
//
// That policy maps to an ordinary PROFILE PREFERENCE, and the profile is ours. Writing
// `webrtc.ip_handling_policy` into `<profile>/Default/Preferences` before the browser starts closes
// it: without it the STUN binding request reaches a socket the page named, with it nothing leaves.
// See gate.TestWebRTCUDPDoesNotLeaveTheFence.
//
// # Agent mode only
//
// The person's window has no fence because they are the one acting. This is written at LAUNCH rather
// than kept as state, so the human launch simply writes the permissive value over it. Nothing has to
// be cleaned up after a crash, and neither launch reads the file to decide anything.
const ipHandlingPolicyPref = "ip_handling_policy"

// applyWebRTCPolicy merges the pref for `mode` into the profile, creating the file if it is absent.
//
// It MERGES: `Preferences` holds everything about this profile that is not a cookie (zoom levels,
// permissions), so writing the file wholesale would throw it away on every start. Read, set one key,
// write back.
func applyWebRTCPolicy(profileDir string, mode browser.Mode) error {
	path := filepath.Join(profileDir, "Default", "Preferences")
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		return fmt.Errorf("preparing the profile's preference directory: %w", err)
	}

	prefs := map[string]any{}
	switch raw, err := os.ReadFile(path); {
	case err == nil:
		if err := json.Unmarshal(raw, &prefs); err != nil {
			// Not fatal, and deliberately so. A Preferences file we cannot parse is one Chromium is
			// about to rewrite anyway; refusing to launch over it would take the pillar down for a
			// reason that fixes itself. What must not happen is launching WITHOUT the policy, so the
			// map is reset and the key is written on its own.
			prefs = map[string]any{}
		}
	case os.IsNotExist(err):
	default:
		return fmt.Errorf("reading the profile's preferences: %w", err)
	}

	section, _ := prefs["webrtc"].(map[string]any)
	if section == nil {
		section = map[string]any{}
	}
	// `default` and not the empty string for human mode: the empty string is a value Chromium reads
	// as "no preference expressed", which is the same outcome by luck rather than by statement.
	if mode == browser.ModeAgent {
		section[ipHandlingPolicyPref] = "disable_non_proxied_udp"
	} else {
		section[ipHandlingPolicyPref] = "default"
	}
	prefs["webrtc"] = section

	encoded, err := json.Marshal(prefs)
	if err != nil {
		return fmt.Errorf("encoding the profile's preferences: %w", err)
	}
	if err := os.WriteFile(path, encoded, 0o644); err != nil {
		return fmt.Errorf("writing the profile's preferences: %w", err)
	}
	return nil
}
