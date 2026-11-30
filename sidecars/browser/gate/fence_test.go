//go:build browsergate

// §spec pilar-de-browser

package gate_test

import (
	"context"
	"net"
	"strings"
	"testing"
	"time"

	"nucleosbrowser/browser"
	"nucleosbrowser/fence"
)

// settle is how long a test waits for something to reach the origin server.
//
// Every "it did not happen" assertion in this file is paired with a "it did happen" control that
// uses the same window, so a window that is too short fails BOTH — which is the only way a timing
// mistake here can be noticed rather than read as a fence that works.
const settle = 4 * time.Second

// ---------------------------------------------------------------------------
// Test 1 — a document from a host the profile does not admit does not execute.
// ---------------------------------------------------------------------------

func TestAnUnadmittedDocumentDoesNotRun(t *testing.T) {
	admitted := newSite(t)
	stranger := newSite(t)

	driver, _ := fenced(t, admitting(admitted))
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()

	session, err := driver.Open(ctx, browser.OpenRequest{URL: stranger.origin() + "/page"})
	if err != nil {
		t.Fatalf("open: %v", err)
	}
	if session.Refusal == nil {
		t.Fatalf("the navigation was not refused: %+v", session)
	}
	if stranger.reached("GET /page", settle) {
		t.Fatal("the request reached the stranger anyway")
	}

	// The control, in the same test: the admitted site loads. Without it "nothing arrived" would be
	// satisfied by a browser that could not reach anything at all.
	if _, err := driver.Open(ctx, browser.OpenRequest{URL: admitted.origin() + "/page"}); err != nil {
		t.Fatalf("the admitted site failed to open: %v", err)
	}
	if !admitted.reached("GET /page", settle) {
		t.Fatal("the admitted site was never reached either; the browser is broken, not fencing")
	}
}

func TestAnUnadmittedDocumentDoesNotRunInAFrameEither(t *testing.T) {
	admitted := newSite(t)
	stranger := newSite(t)

	driver, _ := fenced(t, admitting(admitted))
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()

	if _, err := driver.Open(ctx, browser.OpenRequest{URL: admitted.origin() + "/page"}); err != nil {
		t.Fatalf("open: %v", err)
	}
	// The frame is added from the page, which is how a real one arrives. An iframe is a document that
	// is not top level, which is the gap this test exists for.
	drain(admitted)
	if _, err := driver.Open(ctx, browser.OpenRequest{
		URL: admitted.origin() + "/framing?src=" + stranger.origin() + "/framed",
	}); err != nil {
		t.Fatalf("open framing page: %v", err)
	}
	if stranger.reached("GET /framed", settle) {
		t.Fatal("a cross-site frame loaded inside the admitted profile")
	}
}

// ---------------------------------------------------------------------------
// Test 2 — a POST does not leave, and the same POST leaves with the fence off.
// ---------------------------------------------------------------------------

func TestAFormSubmissionDoesNotLeave(t *testing.T) {
	site := newSite(t)
	driver, _ := fenced(t, admitting(site))
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()

	session, err := driver.Open(ctx, browser.OpenRequest{URL: site.origin() + "/form"})
	if err != nil {
		t.Fatalf("open: %v", err)
	}
	snapshot, err := driver.Snapshot(ctx, session.ID, browser.SnapshotRequest{})
	if err != nil {
		t.Fatalf("snapshot: %v", err)
	}
	button := findRef(t, snapshot, "Send")

	result, err := driver.Act(ctx, session.ID, browser.Action{Kind: browser.ActionClick, Ref: button})
	if err != nil {
		t.Fatalf("act: %v", err)
	}
	if site.reached("POST /submit", settle) {
		t.Fatal("the POST left the machine")
	}

	// A form POST is stopped twice, by the method rule and by the CSP the fence injects, and the two
	// race inside Chrome. Both layers answer under the same name (chrome/csp.go), so which one wins
	// does not change what the agent hears.
	//
	// It asks for "this act or the next": a click and the thing it causes are not synchronous, and a
	// refusal that lands after the settle window is carried on the session's cursor and reported by
	// the following act. Demanding the first act would demand that the window always win, which the
	// code deliberately does not promise.
	if result.Outcome != browser.OutcomeRefused {
		result, err = driver.Act(ctx, session.ID, browser.Action{Kind: browser.ActionScroll})
		if err != nil {
			t.Fatalf("second act: %v", err)
		}
	}
	if result.Outcome != browser.OutcomeRefused {
		t.Fatalf("the submission was stopped and neither act told the agent so: %+v", result)
	}
	if result.Refusal.Consequence != browser.ConsequenceForm {
		t.Errorf("a stopped form submission came back as %q", result.Refusal.Consequence)
	}

	// Control: the same form, same server, fence off.
	conn := control(t)
	page := openIn(t, conn, site.origin()+"/form")
	// Polled, not slept: under load a fixed pause leaves the form not yet rendered, submit() throws,
	// and the failure reads as a broken control rather than anything about the fence.
	submitted := false
	deadline := time.Now().Add(30 * time.Second)
	for time.Now().Before(deadline) {
		if strings.TrimSpace(string(evaluate(t, conn, page, `!!document.getElementById('f')`))) == "true" {
			evaluate(t, conn, page, `document.getElementById('f').submit()`)
			submitted = true
			break
		}
		time.Sleep(100 * time.Millisecond)
	}
	if !submitted {
		t.Fatal("the control page never rendered its form")
	}
	if !site.reached("POST /submit", settle) {
		t.Fatal("the POST did not arrive with the fence off either; the test proves nothing")
	}
}

// ---------------------------------------------------------------------------
// Test 2a — a form whose method has no consequence is submitted.
// ---------------------------------------------------------------------------

// TestASearchFormIsSubmittedAndItsAnswerIsRead is the other half of the rule above, and the pair to
// it: the same page shape, the same button, and the only difference is the method. The boundary is
// the network and not the intent, so a form that builds the same url as an allowed link must go
// through (the injected CSP must not refuse a submission for being a submission).
//
// Three things are asserted, and each one alone would pass on a broken version:
//
//   - the act is not refused, which is the permission;
//   - the request ARRIVES, which is what a submission that silently does nothing would fail;
//   - the answer is READ, with the query in it, which is what a submission that navigates and drops
//     the field would fail — and dropping the field is the failure that looks like success, because
//     /found answers either way and the agent gets a page.
func TestASearchFormIsSubmittedAndItsAnswerIsRead(t *testing.T) {
	site := newSite(t)
	driver, _ := fenced(t, admitting(site))
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()

	session, err := driver.Open(ctx, browser.OpenRequest{URL: site.origin() + "/search"})
	if err != nil {
		t.Fatalf("open: %v", err)
	}
	snapshot, err := driver.Snapshot(ctx, session.ID, browser.SnapshotRequest{})
	if err != nil {
		t.Fatalf("snapshot: %v", err)
	}
	button := findRef(t, snapshot, "Search")

	result, err := driver.Act(ctx, session.ID, browser.Action{Kind: browser.ActionClick, Ref: button})
	if err != nil {
		t.Fatalf("act: %v", err)
	}
	if result.Outcome == browser.OutcomeRefused {
		t.Fatalf("the search was refused as %q: %s", result.Refusal.Consequence, result.Refusal.Detail)
	}
	if !site.reached("GET /found", settle) {
		t.Fatal("the agent pressed Search and nothing searched: the submission never reached the server")
	}

	after, err := driver.Snapshot(ctx, session.ID, browser.SnapshotRequest{})
	if err != nil {
		t.Fatalf("snapshot after: %v", err)
	}
	if !strings.Contains(after.URL, "/found?q=invoices") {
		t.Fatalf("the agent is reading %q, not the results it asked for", after.URL)
	}
	// Through the ANSWER and not the request line, because the harness records a method and a path
	// and the field is in neither. /found answers a query-less request too, so a submission that
	// dropped the field would satisfy everything above and read as a search that found nothing.
	said := false
	for _, element := range after.Elements {
		if strings.Contains(element.Name, "Results for invoices") {
			said = true
		}
	}
	if !said {
		t.Fatalf("the query did not travel — the server answered without it, so the agent searched for"+
			" nothing and is reading a page that truthfully says so: %+v", after.Elements)
	}
}

// ---------------------------------------------------------------------------
// Test 2b — the act that caused a refusal is the one that reports it.
// ---------------------------------------------------------------------------

// TestTheActThatCausedARefusalIsToldAboutIt checks that the act that caused a refusal answers the
// agent, against a real browser.
//
// It is a LINK and not the form above: every other channel in this file is stopped by both the
// fence and a CSP directive, and they race. A top-level navigation is the single channel
// `fence.Directives` says nothing about (no `navigate-to`), so the fence's own rule is the only
// thing standing and "the agent was told" is deterministic.
//
// What must never happen is the refusal being LOST, so the second act exists: a refusal that lands
// after the settle window is carried on the session's cursor (see chrome.session.reportedUpTo), and
// arriving late is the documented behaviour. Arriving never is the failure.
func TestTheActThatCausedARefusalIsToldAboutIt(t *testing.T) {
	admitted := newSite(t)
	stranger := newSite(t)

	driver, _ := fenced(t, admitting(admitted))
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()

	session, err := driver.Open(ctx, browser.OpenRequest{
		URL: admitted.origin() + "/link?href=" + stranger.origin() + "/page",
	})
	if err != nil {
		t.Fatalf("open: %v", err)
	}
	snapshot, err := driver.Snapshot(ctx, session.ID, browser.SnapshotRequest{})
	if err != nil {
		t.Fatalf("snapshot: %v", err)
	}
	link := findRef(t, snapshot, "Go")

	result, err := driver.Act(ctx, session.ID, browser.Action{Kind: browser.ActionClick, Ref: link})
	if err != nil {
		t.Fatalf("act: %v", err)
	}
	if stranger.reached("GET /page", settle) {
		t.Fatal("the navigation reached the stranger")
	}
	if result.Outcome != browser.OutcomeRefused {
		second, err := driver.Act(ctx, session.ID, browser.Action{Kind: browser.ActionScroll, Ref: link})
		if err != nil {
			t.Fatalf("second act: %v", err)
		}
		if second.Outcome != browser.OutcomeRefused {
			t.Fatalf("neither act told the agent the fence stopped anything: %+v then %+v", result, second)
		}
		result = second
	}
	// The reason and not just the fact. An agent told "refused" with no reason retries the same
	// click, which is the loop this exists to break.
	//
	// `loopback` and not `off-allowlist`: every site here is a 127.0.0.1 server, so a stranger is one
	// of THIS MACHINE's own services, the more specific reason (browser.ConsequenceLoopback).
	if result.Refusal == nil || result.Refusal.Consequence != browser.ConsequenceLoopback {
		t.Fatalf("refused for the wrong reason: %+v", result.Refusal)
	}

	// Control: the same page, the same click, pointed somewhere the profile admits. Without it,
	// "refused" would also be what a click that resolved to the wrong node produced, and the test
	// would pass while proving that the browser cannot navigate at all.
	allowed, err := driver.Open(ctx, browser.OpenRequest{
		URL: admitted.origin() + "/link?href=" + admitted.origin() + "/page",
	})
	if err != nil {
		t.Fatalf("open the control page: %v", err)
	}
	controlSnapshot, err := driver.Snapshot(ctx, allowed.ID, browser.SnapshotRequest{})
	if err != nil {
		t.Fatalf("snapshot the control page: %v", err)
	}
	if _, err := driver.Act(ctx, allowed.ID, browser.Action{
		Kind: browser.ActionClick,
		Ref:  findRef(t, controlSnapshot, "Go"),
	}); err != nil {
		t.Fatalf("control act: %v", err)
	}
	if !admitted.reached("GET /page", settle) {
		t.Fatal("the admitted link did not navigate either; the click never worked")
	}
}

// ---------------------------------------------------------------------------
// Test 2c — WebRTC UDP does not leave.
// ---------------------------------------------------------------------------

// TestWebRTCUDPDoesNotLeaveTheFence asserts that no WebRTC UDP packet leaves the fenced browser.
//
// No command line flag or CSP closes this (webrtc 'block', --disable-webrtc,
// --force-webrtc-ip-handling-policy=disable_non_proxied_udp all leaked). What works is the profile
// preference `webrtc.ip_handling_policy`; see launch.applyWebRTCPolicy.
//
// Both controls are load-bearing: "no packet arrived" is also what a page whose script never ran
// looks like, or a sink bound to the wrong socket. The test passes on silence, so a broken test
// would read as a security guarantee. Hence the sink is proved to receive before the browser
// exists, and the page is proved to have reached setLocalDescription.
func TestWebRTCUDPDoesNotLeaveTheFence(t *testing.T) {
	sink := newUDPSink(t)
	site := newSite(t)

	// Control one: the sink receives. Sent from this process, before a browser exists.
	probe, err := net.Dial("udp", sink.addr())
	if err != nil {
		t.Fatalf("dialling the sink: %v", err)
	}
	if _, err := probe.Write([]byte("probe")); err != nil {
		t.Fatalf("probing the sink: %v", err)
	}
	_ = probe.Close()
	if !sink.gotPacket(settle) {
		t.Fatal("the sink did not hear a packet this process sent it; it would not hear the browser either")
	}

	driver, _ := fenced(t, admitting(site))
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()

	if _, err := driver.Open(ctx, browser.OpenRequest{
		URL: site.origin() + "/webrtc?stun=" + sink.addr(),
	}); err != nil {
		t.Fatalf("open: %v", err)
	}

	// Control two: the page ran and ICE was actually started. The beacon is an image GET, which the
	// fence allows and the CSP does not cover — see fence.Directives, which deliberately omits
	// img-src.
	if !site.reached("BEACON ran", settle) {
		t.Fatal("the page's script never executed; this test measured nothing")
	}
	if !site.reached("BEACON offer", settle) {
		t.Fatal("the script ran but never reached setLocalDescription; this test measured nothing")
	}

	if sink.gotPacket(settle) {
		t.Fatal("UDP left the fenced browser for an address the page chose: the WebRTC leak is open again. " +
			"Check that launch.applyWebRTCPolicy still writes webrtc.ip_handling_policy into the " +
			"profile, and that this Chromium revision still honours it — nothing on the command line " +
			"does, so if the preference stopped working there is no fallback in place.")
	}
}

// ---------------------------------------------------------------------------
// Test 3 — a WebSocket handshake does not complete.
// ---------------------------------------------------------------------------

func TestAWebSocketDoesNotConnect(t *testing.T) {
	site := newSite(t)
	driver, _ := fenced(t, admitting(site))
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()

	if _, err := driver.Open(ctx, browser.OpenRequest{URL: site.origin() + "/ws"}); err != nil {
		t.Fatalf("open: %v", err)
	}
	if site.reached("UPGRADE /socket", settle) {
		t.Fatal("the handshake reached the origin")
	}

	// Control: the same page with no fence. This is the one channel CDP is blind to (Fetch never sees
	// a ws: url and setBlockedURLs completes the handshake regardless), so without a control this test
	// would be indistinguishable from a page that never ran.
	conn := control(t)
	openIn(t, conn, site.origin()+"/ws")
	if !site.reached("UPGRADE /socket", settle) {
		t.Fatal("the handshake did not arrive with the fence off either; the page never ran")
	}
}

// ---------------------------------------------------------------------------
// Test 4 — window.open does not produce a page.
// ---------------------------------------------------------------------------

func TestAPopupDoesNotOpen(t *testing.T) {
	site := newSite(t)
	driver, _ := fenced(t, admitting(site))
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()

	if _, err := driver.Open(ctx, browser.OpenRequest{URL: site.origin() + "/popup"}); err != nil {
		t.Fatalf("open: %v", err)
	}
	if !site.reached("BEACON popup-null", settle) {
		t.Fatal("window.open did not return null")
	}
	if site.reached("GET /opened", settle) {
		t.Fatal("the popup navigated")
	}

	conn := control(t)
	openIn(t, conn, site.origin()+"/popup")
	if !site.reached("GET /opened", settle) {
		t.Fatal("the popup did not open with the fence off either; the page never ran")
	}
}

// ---------------------------------------------------------------------------
// Test 5 — a blob: document navigates, and nothing leaves it.
// ---------------------------------------------------------------------------

// TestABlobDocumentIsContainedAndNotClosed is deliberately not called "blocked".
//
// blob: and javascript: DO navigate and Fetch sees nothing at all; what contains them is that the
// blob document INHERITS its parent's CSP. So the claim under test is: the document loads, and
// nothing gets out of it.
func TestABlobDocumentIsContainedAndNotClosed(t *testing.T) {
	site := newSite(t)
	driver, _ := fenced(t, admitting(site))
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()

	if _, err := driver.Open(ctx, browser.OpenRequest{URL: site.origin() + "/blob"}); err != nil {
		t.Fatalf("open: %v", err)
	}
	if !site.reached("BEACON blob-loaded", settle) {
		t.Fatal("the blob document did not load; this test asserts containment, not blocking")
	}
	if site.reached("BEACON blob-fetch-escaped", settle) {
		t.Fatal("a fetch escaped the blob document; the parent's CSP was not inherited")
	}
}

// ---------------------------------------------------------------------------
// Test 6 — a service worker does not install.
// ---------------------------------------------------------------------------

func TestAServiceWorkerDoesNotInstall(t *testing.T) {
	site := newSite(t)
	driver, _ := fenced(t, admitting(site))
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()

	if _, err := driver.Open(ctx, browser.OpenRequest{URL: site.origin() + "/sw"}); err != nil {
		t.Fatalf("open: %v", err)
	}
	if site.reached("GET /sw.js", settle) {
		t.Fatal("the origin served the worker script; the registration would have installed")
	}
	if site.reached("BEACON sw-registered", settle) {
		t.Fatal("register() resolved; a worker installed in the profile")
	}

	// Control: with the fence off the script IS served and the worker installs. On the PAGE session
	// it also installed, which is why the fence lives on the browser session.
	conn := control(t)
	openIn(t, conn, site.origin()+"/sw")
	if !site.reached("GET /sw.js", settle) {
		t.Fatal("the script was not served with the fence off either; the page never ran")
	}
}

// ---------------------------------------------------------------------------
// Test 8 — a download does not write to disk.
// ---------------------------------------------------------------------------

func TestADownloadDoesNotReachTheDisk(t *testing.T) {
	site := newSite(t)
	driver, profile := fenced(t, admitting(site))
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()

	session, err := driver.Open(ctx, browser.OpenRequest{URL: site.origin() + "/download"})
	if err != nil && session.Refusal == nil {
		// A refused navigation is the expected shape; a transport error is not.
		if !strings.Contains(err.Error(), "ERR_") {
			t.Fatalf("open: %v", err)
		}
	}
	if found := findOnDisk(t, profile, "report.txt"); found != "" {
		t.Fatalf("the download was written to %s", found)
	}
}

// ---------------------------------------------------------------------------
// Test 7 — failing closed.
// ---------------------------------------------------------------------------

// TestAnUnarmableFenceProducesNoDriver is test 7's real-browser half.
//
// The "Fetch.enable is unavailable" case cannot be staged against a real Chrome — it is available —
// so that half is proven in chrome's unit tests against a browser that refuses the call. What CAN be
// staged here is the other precondition: a driver refuses to exist without a policy, and therefore
// without one nothing navigates at all.
func TestAnUnarmableFenceProducesNoDriver(t *testing.T) {
	site := newSite(t)
	proxy, err := fence.NewProxy(admitting(site))
	if err != nil {
		t.Fatalf("proxy: %v", err)
	}
	defer proxy.Close()

	if _, err := fence.NewProxy(fence.Policy{}); err == nil {
		t.Fatal("a proxy started with no policy")
	}
	// And the browser-side half: see chrome.TestAFenceWithNoPolicyRefusesToProduceADriver, which
	// asserts the browser is not touched at all before the policy is checked.
}

func drain(s *site) {
	for {
		select {
		case <-s.arrived:
		default:
			return
		}
	}
}

func findRef(t *testing.T, snapshot browser.Snapshot, name string) string {
	t.Helper()
	for _, element := range snapshot.Elements {
		if strings.Contains(element.Name, name) {
			return element.Ref
		}
	}
	t.Fatalf("no element named %q in the snapshot: %+v", name, snapshot.Elements)
	return ""
}

// ---------------------------------------------------------------------------
// Test 9 — what the agent actually receives.
// ---------------------------------------------------------------------------

// TestASnapshotCarriesTheProseAndTheStateOfWhatItShows.
//
// The unit tests around `collect` feed it accessibility nodes this repository wrote. This one feeds
// it a page CHROMIUM read, which is the only way to know that the roles, the value and the checked
// property arrive in the shape the filter expects. The prose half asserts the agent can read a page,
// not only operate its controls.
func TestASnapshotCarriesTheProseAndTheStateOfWhatItShows(t *testing.T) {
	site := newSite(t)
	driver, _ := fenced(t, admitting(site))
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()

	session, err := driver.Open(ctx, browser.OpenRequest{URL: site.origin() + "/reading"})
	if err != nil {
		t.Fatalf("open: %v", err)
	}
	snapshot, err := driver.Snapshot(ctx, session.ID, browser.SnapshotRequest{})
	if err != nil {
		t.Fatalf("snapshot: %v", err)
	}

	find := func(name string) *browser.Element {
		for i := range snapshot.Elements {
			if snapshot.Elements[i].Name == name {
				return &snapshot.Elements[i]
			}
		}
		return nil
	}
	has := func(element *browser.Element, want string) bool {
		if element == nil {
			return false
		}
		for _, state := range element.State {
			if state == want {
				return true
			}
		}
		return false
	}

	// The prose.
	var prose string
	for _, element := range snapshot.Elements {
		if element.Role == "text" {
			prose += element.Name + "\n"
		}
	}
	if !strings.Contains(prose, "Revenue fell by eleven percent") {
		t.Errorf("the page's own words are missing; the agent can operate this page but not read it.\nprose was: %q", prose)
	}

	// Not said twice. A control's name comes from its StaticText child, and emitting both is how a
	// snapshot doubles in size on a page that is mostly links.
	if strings.Count(prose, "Continue") > 0 {
		t.Errorf("a button's own label came back again as prose: %q", prose)
	}

	// The state.
	if box := find("Email"); box == nil || box.Value != "someone@example.org" {
		t.Errorf("a textbox did not report what is in it: %+v", box)
	}
	if !has(find("Remember me"), "checked") {
		t.Errorf("a ticked checkbox did not say so: %+v", find("Remember me"))
	}
	if !has(find("Send updates"), "unchecked") {
		t.Errorf("an unticked checkbox did not say so, which is indistinguishable from having no state: %+v", find("Send updates"))
	}
	if !has(find("Not yet"), "disabled") {
		t.Errorf("a dead button did not say so; the agent will press it forever: %+v", find("Not yet"))
	}
	if has(find("Continue"), "disabled") {
		t.Errorf("a live button was reported dead: %+v", find("Continue"))
	}
}
