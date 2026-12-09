// §spec pilar-de-browser

// Package launch owns the Chromium on disk: where it lives, how it is fetched, how it is started,
// and how its absence is reported.
//
// # The containment findings live here as flags
//
// Which containment mechanisms actually work in Chrome 151 was measured, and the results are flags
// rather than paragraphs, because a paragraph cannot fail a test.
//
// The difference between agent mode and human mode IS the fence. Read Args as two lists and the
// security model is the diff between them.
package launch

import (
	"errors"
	"fmt"

	"nucleosbrowser/browser"
)

// ErrNoProxy is the argv-level form of "if the interceptor is not attached, the tab does not
// navigate".
//
// A proxy is not an optimisation: a WebSocket handshake ignores Network.setBlockedURLs and is
// invisible to Fetch interception, so the proxy is the only mechanism that sees it. An agent-mode
// command line without one has a hole in the fence, and this package refuses to build it.
var ErrNoProxy = errors.New("launch: agent mode requires a proxy address, refusing to build an unfenced command line")

// Options is everything the núcleo decides about one launch.
//
// ProfileDir is chosen by the núcleo, never by the agent — see browser.OpenRequest, which has no
// profile field for the same reason.
type Options struct {
	ExecutablePath string
	ProfileDir     string
	Mode           browser.Mode
	// ProxyAddr is the loopback address of the fence's proxy, "127.0.0.1:port". Required in agent
	// mode; ignored in human mode, where the person is the one deciding what to click.
	ProxyAddr string
	// CacheMB caps this profile's disk cache (cache_size_mb). Zero takes DefaultCacheMB rather than
	// meaning "unlimited": nothing else bounds how much ONE profile grows.
	CacheMB int
	// Visible runs the agent's browser headful (agent mode only; ignored in human mode). The fence
	// is unchanged: proxy, bypass list and about:blank all stay.
	Visible bool
}

// DefaultCacheMB matches the value shipped in `~/.nucleos/browser.yaml`.
const DefaultCacheMB = 100

// Args builds the command line, or refuses to.
func Args(opts Options) ([]string, error) {
	if opts.ExecutablePath == "" {
		return nil, errors.New("launch: no chromium executable")
	}
	if opts.ProfileDir == "" {
		return nil, errors.New("launch: no profile directory")
	}

	cacheMB := opts.CacheMB
	if cacheMB <= 0 {
		cacheMB = DefaultCacheMB
	}

	args := []string{
		// The browser is driven over the DevTools pipe, so no TCP port is opened at all: only this
		// process holds the pipe ends, and no other local process can attach and bypass the fence.
		// Windows additionally needs --remote-debugging-io-pipes=<read>,<write>, which names handles
		// that exist only after the pipes are made; launch adds it at start (see wirePipes).
		"--remote-debugging-pipe",
		"--user-data-dir=" + opts.ProfileDir,
		// In bytes, and applied in BOTH modes: the person's headful session is the one that visits a
		// video site.
		fmt.Sprintf("--disk-cache-size=%d", int64(cacheMB)<<20),
		"--no-first-run",
		"--no-default-browser-check",
		"--disable-background-networking",
		"--disable-component-update",
		"--disable-search-engine-choice-screen",

		// The crash reporter. These three do NOT remove the crashpad-handler process, which keeps
		// running with --url=https://clients2.google.com/cr/report under every combination tried.
		// They are passed anyway because they cost nothing and bear on upload consent, but the
		// channel is not closed. Whether anything is ever uploaded was not proven either way.
		"--disable-crash-reporter",
		"--disable-breakpad",
		"--no-report-upload",
	}

	if opts.Mode == browser.ModeHuman {
		// A person is at the wheel. No fence, no headless, and deliberately no popup blocking:
		// this is the mode that exists so a human can complete the login or the OAuth popup the
		// agent is not allowed to.
		return args, nil
	}

	if opts.ProxyAddr == "" {
		return nil, ErrNoProxy
	}

	if !opts.Visible {
		// There is no third rendering state: agent mode is headless unless the panel asked for a
		// visible one (a window rendering where nobody asked was rejected on security and VRAM grounds).
		args = append(args, "--headless=new")
	}

	args = append(args,
		// The fence's choke point: the proxy sees a WebSocket handshake as `CONNECT host:port` and
		// can refuse it, a channel CDP cannot see at all.
		"--proxy-server=http://"+opts.ProxyAddr,
		// Loopback is bypassed unless this is set, and the fence has to see loopback too —
		// otherwise a page reaching 127.0.0.1 walks straight past it.
		"--proxy-bypass-list=<-loopback>",

		// The startup page. Without it Chrome opens the New Tab Page, whose OneGoogle module and
		// logging reach ogads-pa.clients6.google.com and play.google.com/log, and
		// --disable-background-networking does not cover the NTP's own modules.
		//
		// The fence refuses all of it, but a refusal is recorded per session and the next act reports
		// the head of that record (see chrome.Driver.newRefusal), so the browser's own traffic would
		// be handed to the agent as the consequence of ITS click. The fence cannot tell whose request
		// it stopped, so the source is removed.
		//
		// Agent mode only: a person's window keeps their New Tab Page.
		"about:blank",
	)

	if !opts.Visible {
		// window.open returns null and no target is created. The cleaner of the two mechanisms (the
		// other is auto-attach, which leaves a target to reason about). Omitted when Visible: new
		// windows in a visible agent session rely on the driver's paused close instead.
		args = append(args, "--block-new-web-contents")
	}
	return args, nil
}

// WebRTCIsNotClosedByAnyFlag documents that nothing in Args closes WebRTC, and points at what does.
//
// Tried and failed: CSP `webrtc 'block'` (ignored by Chrome 151), --disable-features=WebRtc,
// --disable-blink-features=RTCPeerConnection and --disable-webrtc (none remove the global), deleting
// the global on every new document (survives in a cross-site iframe even with recursive auto-attach
// and the target paused before it runs), and --force-webrtc-ip-handling-policy=disable_non_proxied_udp
// together with a working proxy (a UDP packet still reached a page-chosen address).
//
// What closes it: `WebRtcIPHandlingPolicy` is an enterprise policy that maps to an ordinary profile
// preference. The policy needs an elevated shell to set (even under HKCU, whose `SOFTWARE\Policies`
// grants write to Administrators only), but the preference is in a file we own. See
// applyWebRTCPolicy in webrtc.go, and gate.TestWebRTCUDPDoesNotLeaveTheFence.
//
// This constant stays so that a future reader reaching for a flag finds the list of those that do
// not work.
const WebRTCIsNotClosedByAnyFlag = "spec §6.2b: no command-line flag closes WebRTC; the profile preference does (webrtc.go)"

// String renders an argv for a log line without leaking the profile path's contents.
func String(args []string) string {
	return fmt.Sprintf("%v", args)
}
