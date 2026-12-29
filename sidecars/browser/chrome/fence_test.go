// §spec pilar-de-browser

package chrome

import (
	"context"
	"encoding/json"
	"errors"
	"strings"
	"sync"
	"testing"
	"time"

	"nucleosbrowser/browser"
	"nucleosbrowser/cdp/cdptest"
	"nucleosbrowser/fence"
)

// waitForCall polls until the driver makes a call, or gives up.
//
// Polling rather than a channel: a paused request nobody answers must surface as a named failure,
// not a hung suite.
func waitForCall(t *testing.T, fake *cdptest.Browser, method string) cdptest.Call {
	t.Helper()
	deadline := time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) {
		for _, call := range fake.Calls() {
			if call.Method == method {
				return call
			}
		}
		time.Sleep(10 * time.Millisecond)
	}
	t.Fatalf("%s never happened; the paused request was left unanswered: %v", method, fake.Methods())
	return cdptest.Call{}
}

func hasCall(fake *cdptest.Browser, method string) bool {
	for _, call := range fake.Calls() {
		if call.Method == method {
			return true
		}
	}
	return false
}

func pauseRequest(fake *cdptest.Browser, session string, request map[string]any) {
	fake.Emit(session, "Fetch.requestPaused", request)
}

func requestStage(url, method, resourceType string, headers map[string]any) map[string]any {
	if headers == nil {
		headers = map[string]any{}
	}
	return map[string]any{
		"requestId":    "R1",
		"frameId":      "F1",
		"resourceType": resourceType,
		"request": map[string]any{
			"url":     url,
			"method":  method,
			"headers": headers,
		},
	}
}

// TestTheFenceAnswersEveryPausedRequest: EVERY case asserts that an answer happened, so a case
// that expects a block cannot pass by the request being silently dropped, which wedges the renderer
// and looks like the fence working.
func TestTheFenceAnswersEveryPausedRequest(t *testing.T) {
	project := fence.Policy{Profile: fence.Project, Origins: []string{"https://example.org"}}
	ephemeral := fence.Policy{Profile: fence.Ephemeral}

	cases := []struct {
		name    string
		policy  fence.Policy
		paused  map[string]any
		blocked bool
	}{
		{
			name:   "a GET for a listed document passes",
			policy: project,
			paused: requestStage("https://example.org/page", "GET", "Document", nil),
		},
		{
			name:    "a POST is a form submission and does not leave",
			policy:  project,
			paused:  requestStage("https://example.org/page", "POST", "Document", nil),
			blocked: true,
		},
		{
			name:    "a DELETE from a script does not leave either",
			policy:  project,
			paused:  requestStage("https://example.org/api/thing", "DELETE", "XHR", nil),
			blocked: true,
		},
		{
			name:   "an off-list sub-resource passes: the allowlist is about documents",
			policy: project,
			paused: requestStage("https://cdn.example.net/app.js", "GET", "Script", nil),
		},
		{
			name:    "an off-list document does not run next to the cookies",
			policy:  project,
			paused:  requestStage("https://evil.example.net/page", "GET", "Document", nil),
			blocked: true,
		},
		{
			name:    "an off-list document in a FRAME is the same rule",
			policy:  project,
			paused:  requestStage("https://evil.example.net/frame", "GET", "Document", nil),
			blocked: true,
		},
		{
			name:   "the same document is fine in an ephemeral profile: there is nothing to spend",
			policy: ephemeral,
			paused: requestStage("https://evil.example.net/page", "GET", "Document", nil),
		},
		{
			name:   "a subdomain of a listed host is NOT the listed host",
			policy: fence.Policy{Profile: fence.Project, Origins: []string{"https://jira.example.com"}},
			paused: requestStage("https://evil.jira.example.com/x", "GET", "Document", nil),
			// Blocked, and named separately from the case above because this is the match rule
			// itself failing, not the list being short.
			blocked: true,
		},
		{
			name:    "an http document never matches an https entry",
			policy:  project,
			paused:  requestStage("http://example.org/page", "GET", "Document", nil),
			blocked: true,
		},
		{
			name:    "a file: url is not a channel this browser speaks",
			policy:  ephemeral,
			paused:  requestStage("file:///C:/Users/secrets.txt", "GET", "Document", nil),
			blocked: true,
		},
		{
			name:   "a websocket upgrade, if Fetch ever shows us one",
			policy: ephemeral,
			paused: requestStage("https://example.org/socket", "GET", "Other",
				map[string]any{"Upgrade": "websocket", "Connection": "Upgrade"}),
			blocked: true,
		},
	}

	for _, testCase := range cases {
		t.Run(testCase.name, func(t *testing.T) {
			fake, conn := dial(t)
			if _, err := Connect(context.Background(), conn, testCase.policy); err != nil {
				t.Fatalf("connect: %v", err)
			}
			pauseRequest(fake, "S1", testCase.paused)

			want := "Fetch.continueRequest"
			if testCase.blocked {
				want = "Fetch.failRequest"
			}
			call := waitForCall(t, fake, want)
			if call.Session != "S1" {
				t.Errorf("answered on session %q, not the one that paused", call.Session)
			}
			if other := map[bool]string{true: "Fetch.continueRequest", false: "Fetch.failRequest"}[testCase.blocked]; hasCall(fake, other) {
				t.Errorf("the request was answered twice, once with %s", other)
			}
		})
	}
}

// TestAnUnansweredContinueBecomesAFailure is the anti-wedge rule with the browser fighting back.
//
// If continueRequest is rejected and the driver just returns, the request stays paused and the
// renderer hangs, indistinguishable from a blocked page.
func TestAnUnansweredContinueBecomesAFailure(t *testing.T) {
	fake, conn := dial(t)
	fake.Handle("Fetch.continueRequest", func(cdptest.Call) (any, error) {
		return nil, errors.New("Invalid InterceptionId")
	})
	if _, err := Connect(context.Background(), conn, projectPolicy()); err != nil {
		t.Fatalf("connect: %v", err)
	}

	pauseRequest(fake, "S1", requestStage("https://example.org/page", "GET", "Document", nil))
	waitForCall(t, fake, "Fetch.failRequest")
}

// TestADocumentResponseCarriesTheFence. The CSP is the layer that closes wss: and contains blob:,
// and it only exists where it is injected.
func TestADocumentResponseCarriesTheFence(t *testing.T) {
	fake, conn := dial(t)
	if _, err := Connect(context.Background(), conn, projectPolicy()); err != nil {
		t.Fatalf("connect: %v", err)
	}

	paused := requestStage("https://example.org/page", "GET", "Document", nil)
	paused["responseStatusCode"] = 200
	paused["responseHeaders"] = []map[string]any{
		{"name": "Content-Type", "value": "text/html"},
		{"name": "Content-Security-Policy", "value": "script-src 'self'"},
	}
	pauseRequest(fake, "S1", paused)

	call := waitForCall(t, fake, "Fetch.continueResponse")
	var params struct {
		ResponseHeaders []fence.Header `json:"responseHeaders"`
	}
	if err := json.Unmarshal(call.Params, &params); err != nil {
		t.Fatalf("params: %v", err)
	}
	if !fence.CarriesFence(params.ResponseHeaders) {
		t.Fatalf("the document went through without the fence's CSP: %+v", params.ResponseHeaders)
	}

	// The page's own policy has to survive. Two CSP headers intersect; one that replaced the other
	// would be the fence quietly relaxing a site that was stricter than we are.
	var kept bool
	for _, header := range params.ResponseHeaders {
		if header.Value == "script-src 'self'" {
			kept = true
		}
	}
	if !kept {
		t.Errorf("the page's own CSP was dropped: %+v", params.ResponseHeaders)
	}
}

// TestASubresourceResponseIsNotInterceptedTwice. The control for the case above: a response stage
// on every resource would double the cost of each page load.
func TestASubresourceResponseIsNotInterceptedTwice(t *testing.T) {
	fake, conn := dial(t)
	if _, err := Connect(context.Background(), conn, projectPolicy()); err != nil {
		t.Fatalf("connect: %v", err)
	}
	pauseRequest(fake, "S1", requestStage("https://example.org/app.css", "GET", "Stylesheet", nil))

	call := waitForCall(t, fake, "Fetch.continueRequest")
	var params map[string]any
	if err := json.Unmarshal(call.Params, &params); err != nil {
		t.Fatalf("params: %v", err)
	}
	if params["interceptResponse"] == true {
		t.Error("a stylesheet asked for a response stage it has no use for")
	}
}

// TestADownloadIsRefusedAtTheResponse.
func TestADownloadIsRefusedAtTheResponse(t *testing.T) {
	fake, conn := dial(t)
	if _, err := Connect(context.Background(), conn, projectPolicy()); err != nil {
		t.Fatalf("connect: %v", err)
	}

	paused := requestStage("https://example.org/report.pdf", "GET", "Other", nil)
	paused["responseStatusCode"] = 200
	paused["responseHeaders"] = []map[string]any{
		{"name": "Content-Disposition", "value": `attachment; filename="report.pdf"`},
	}
	pauseRequest(fake, "S1", paused)

	waitForCall(t, fake, "Fetch.failRequest")
	if hasCall(fake, "Fetch.continueResponse") {
		t.Error("the download was continued as well as failed")
	}
}

// TestDownloadsAreDeniedAtTheBrowser is the other half of test 8: the mechanism that covers a
// download the interception never sees.
func TestDownloadsAreDeniedAtTheBrowser(t *testing.T) {
	fake, conn := dial(t)
	if _, err := Connect(context.Background(), conn, projectPolicy()); err != nil {
		t.Fatalf("connect: %v", err)
	}
	call := waitForCall(t, fake, "Browser.setDownloadBehavior")
	var params struct {
		Behavior string `json:"behavior"`
	}
	if err := json.Unmarshal(call.Params, &params); err != nil {
		t.Fatalf("params: %v", err)
	}
	if params.Behavior != "deny" {
		t.Fatalf("downloads are set to %q", params.Behavior)
	}
}

// TestAFenceWithNoPolicyRefusesToProduceADriver. The same rule applied to configuration: a fence
// enforcing a default is a fence nobody chose.
func TestAFenceWithNoPolicyRefusesToProduceADriver(t *testing.T) {
	fake, conn := dial(t)
	driver, err := Connect(context.Background(), conn, fence.Policy{})
	if !errors.Is(err, browser.ErrFenceNotAttached) {
		t.Fatalf("got %v, want ErrFenceNotAttached", err)
	}
	if driver != nil {
		t.Fatal("a Driver was handed back with no policy")
	}
	if len(fake.Calls()) != 0 {
		// Checked, and not merely implied by the error: the policy must be rejected BEFORE the
		// browser is touched, or there is a window in which interception is on and enforcing
		// nothing.
		t.Errorf("the browser was touched before the policy was checked: %v", fake.Methods())
	}
}

func TestDownloadDenialFailingRefusesToProduceADriver(t *testing.T) {
	fake, conn := dial(t)
	fake.Handle("Browser.setDownloadBehavior", func(cdptest.Call) (any, error) {
		return nil, errors.New("'Browser.setDownloadBehavior' wasn't found")
	})
	if _, err := Connect(context.Background(), conn, projectPolicy()); !errors.Is(err, browser.ErrFenceNotAttached) {
		t.Fatalf("got %v, want ErrFenceNotAttached", err)
	}
}

// TestAPopupIsClosedAndReported. The popup is found by openerId, and the driver
// closes it rather than watching it: a headless popup is invisible by construction.
func TestAPopupIsClosedAndReported(t *testing.T) {
	fake, conn := dial(t)
	autoAttachOnCreate(fake)
	driver, err := Connect(context.Background(), conn, projectPolicy())
	if err != nil {
		t.Fatalf("connect: %v", err)
	}
	session, err := driver.Open(context.Background(), browser.OpenRequest{URL: "https://example.org/"})
	if err != nil {
		t.Fatalf("open: %v", err)
	}

	before := driver.refusalCount()
	fake.Emit("", "Target.attachedToTarget", map[string]any{
		"sessionId": "S2",
		"targetInfo": map[string]any{
			"targetId": "T2",
			"type":     "page",
			"openerId": "T1",
			"url":      "",
		},
		"waitingForDebugger": true,
	})

	waitForCall(t, fake, "Target.closeTarget")
	refusal := driver.refusalFor(context.Background(), session.ID, before)
	if refusal == nil {
		t.Fatal("the popup was closed without telling the session that opened it")
	}
	if refusal.Consequence != browser.ConsequenceNewTarget {
		t.Errorf("reported as %q", refusal.Consequence)
	}
}

// TestActReportsWhatTheFenceStopped checks that the act that caused it answers to the
// agent, and is the reason Act pays for a settle window.
func TestActReportsWhatTheFenceStopped(t *testing.T) {
	fake, conn := dial(t)
	autoAttachOnCreate(fake)
	fake.Handle("DOM.resolveNode", func(cdptest.Call) (any, error) {
		return map[string]any{"object": map[string]any{"objectId": "O1"}}, nil
	})
	fake.Handle("Runtime.callFunctionOn", func(cdptest.Call) (any, error) { return reachable(), nil })
	fake.Handle("Input.dispatchMouseEvent", func(call cdptest.Call) (any, error) {
		// The click causes the request, exactly as a real one would: not before the release.
		if strings.Contains(string(call.Params), "mouseReleased") {
			go pauseRequest(fake, "S1", requestStage("https://example.org/delete", "DELETE", "Document", nil))
		}
		return map[string]any{}, nil
	})
	mainFrameIsF1(fake)

	driver, err := Connect(context.Background(), conn, projectPolicy())
	if err != nil {
		t.Fatalf("connect: %v", err)
	}
	session, err := driver.Open(context.Background(), browser.OpenRequest{URL: "https://example.org/"})
	if err != nil {
		t.Fatalf("open: %v", err)
	}
	driver.mu.Lock()
	giveRef(fake, driver.sessions[session.ID], nodeKey{session: "S1", backend: 42})
	driver.mu.Unlock()

	result, err := driver.Act(context.Background(), session.ID, browser.Action{
		Kind: browser.ActionClick,
		Ref:  "e1",
	})
	if err != nil {
		t.Fatalf("act: %v", err)
	}
	if result.Outcome != browser.OutcomeRefused || !result.Valid() {
		t.Fatalf("got %+v, want a refusal", result)
	}
	if result.Refusal.Consequence != browser.ConsequenceForm {
		t.Errorf("reported as %q, want a submission", result.Refusal.Consequence)
	}
}

// TestAnActThatCausesNothingIsDone is the control for the test above. Without it, an Act that
// returned a refusal unconditionally would pass — and the agent would be told it may do nothing.
func TestAnActThatCausesNothingIsDone(t *testing.T) {
	fake, conn := dial(t)
	autoAttachOnCreate(fake)
	fake.Handle("DOM.resolveNode", func(cdptest.Call) (any, error) {
		return map[string]any{"object": map[string]any{"objectId": "O1"}}, nil
	})
	// Builds its own driver rather than going through connected(t), so it needs the answer a click
	// asks the page for before it presses anything.
	fake.Handle("Runtime.callFunctionOn", func(cdptest.Call) (any, error) { return reachable(), nil })

	driver, err := Connect(context.Background(), conn, projectPolicy())
	if err != nil {
		t.Fatalf("connect: %v", err)
	}
	session, err := driver.Open(context.Background(), browser.OpenRequest{URL: "https://example.org/"})
	if err != nil {
		t.Fatalf("open: %v", err)
	}
	driver.mu.Lock()
	giveRef(fake, driver.sessions[session.ID], nodeKey{session: "S1", backend: 42})
	driver.mu.Unlock()

	result, err := driver.Act(context.Background(), session.ID, browser.Action{
		Kind: browser.ActionClick,
		Ref:  "e1",
	})
	if err != nil {
		t.Fatalf("act: %v", err)
	}
	if result.Outcome != browser.OutcomeDone {
		t.Fatalf("got %+v, want done", result)
	}
}

// TestOpenReportsTheUrlItLandedOn. The decision is made on the requested url AND the final one, so a
// driver that echoed the request back would make that decision impossible.
func TestOpenReportsTheUrlItLandedOn(t *testing.T) {
	fake, conn := dial(t)
	autoAttachOnCreate(fake)
	driver, err := Connect(context.Background(), conn, projectPolicy())
	if err != nil {
		t.Fatalf("connect: %v", err)
	}
	session, err := driver.Open(context.Background(), browser.OpenRequest{URL: "https://example.org/"})
	if err != nil {
		t.Fatalf("open: %v", err)
	}
	if session.RequestedURL != "https://example.org/" {
		t.Errorf("requested url is %q", session.RequestedURL)
	}
	if session.FinalURL != "https://example.org/landed" {
		t.Errorf("final url is %q; the driver echoed the request instead of reading the target", session.FinalURL)
	}
}

// TestOpenReportsARefusedNavigationAsAValue. A blocked navigation is an answer, not a broken
// browser: the agent's next move is an ephemeral profile, not a retry.
func TestOpenReportsARefusedNavigationAsAValue(t *testing.T) {
	fake, conn := dial(t)
	autoAttachOnCreate(fake)
	// The paused request is raised BY the navigation, not beside it on a timer: under -race a timed
	// refusal could land before Open had counted. The ordering is under test, so reproduce the
	// causality rather than approximate it with a sleep.
	fake.Handle("Page.navigate", func(cdptest.Call) (any, error) {
		pauseRequest(fake, "S1", requestStage("https://evil.example.net/", "GET", "Document", nil))
		return map[string]any{"frameId": "F1", "errorText": "net::ERR_BLOCKED_BY_CLIENT"}, nil
	})
	mainFrameIsF1(fake)
	driver, err := Connect(context.Background(), conn, projectPolicy())
	if err != nil {
		t.Fatalf("connect: %v", err)
	}

	session, err := driver.Open(context.Background(), browser.OpenRequest{URL: "https://evil.example.net/"})
	if err != nil {
		t.Fatalf("a refused navigation must not be an error: %v", err)
	}
	if session.Refusal == nil {
		t.Fatal("the session came back with no refusal on it")
	}
	if session.Refusal.Consequence != browser.ConsequenceOffAllowlist {
		t.Errorf("reported as %q", session.Refusal.Consequence)
	}
	if session.FinalURL != "" {
		t.Errorf("a refused navigation reported a final url: %q", session.FinalURL)
	}
}

// TestANavigationThatFailsForRealIsStillAnError is the control for the test above: without it,
// mapping every errorText to a refusal would hide a browser that cannot reach the network.
func TestANavigationThatFailsForRealIsStillAnError(t *testing.T) {
	fake, conn := dial(t)
	autoAttachOnCreate(fake)
	fake.Handle("Page.navigate", func(cdptest.Call) (any, error) {
		return map[string]any{"frameId": "F1", "errorText": "net::ERR_NAME_NOT_RESOLVED"}, nil
	})
	driver, err := Connect(context.Background(), conn, projectPolicy())
	if err != nil {
		t.Fatalf("connect: %v", err)
	}
	if _, err := driver.Open(context.Background(), browser.OpenRequest{URL: "https://example.org/"}); err == nil {
		t.Fatal("a browser that could not resolve a name reported success")
	}
}

// TestVisibleAgentModePopupIsClosedPausedAndNeverResumed. A visible window changes nothing for the
// agent: its popup is closed while still paused on the debugger (spike G4d: a resumed page has already
// run its first script) and the popup's session is never told to run.
func TestVisibleAgentModePopupIsClosedPausedAndNeverResumed(t *testing.T) {
	fake, conn := dial(t)
	autoAttachOnCreate(fake)
	driver, err := Connect(context.Background(), conn, projectPolicy())
	if err != nil {
		t.Fatalf("connect: %v", err)
	}
	driver.MakeVisible(func(bool) {})
	session, err := driver.Open(context.Background(), browser.OpenRequest{URL: "https://example.org/"})
	if err != nil {
		t.Fatalf("open: %v", err)
	}

	before := driver.refusalCount()
	fake.Emit("", "Target.attachedToTarget", map[string]any{
		"sessionId": "S2",
		"targetInfo": map[string]any{
			"targetId": "T2",
			"type":     "page",
			"openerId": "T1",
			"url":      "",
		},
		"waitingForDebugger": true,
	})

	waitForCall(t, fake, "Target.closeTarget")
	for _, call := range callsTo(fake, "Runtime.runIfWaitingForDebugger") {
		if call.Session == "S2" {
			t.Errorf("the agent's popup was resumed before it was closed: %v", fake.Methods())
		}
	}
	if refusal := driver.refusalFor(context.Background(), session.ID, before); refusal == nil {
		t.Error("the popup was closed without telling the session that opened it")
	}
}

// mainFrameIsF1 answers the frame tree, so the frame requestStage names is the session main frame.
func mainFrameIsF1(fake *cdptest.Browser) {
	fake.Handle("Page.getFrameTree", func(cdptest.Call) (any, error) {
		return map[string]any{"frameTree": map[string]any{"frame": map[string]any{"id": "F1"}}}, nil
	})
}

// inFrame is a request stage raised by another frame than the main one.
func inFrame(frame string, stage map[string]any) map[string]any {
	stage["frameId"] = frame
	return stage
}

// stopped raises the requests and returns once the driver has recorded every one.
func stopped(fake *cdptest.Browser, driver *Driver, stages ...map[string]any) {
	want := driver.refusalCount() + len(stages)
	for _, stage := range stages {
		pauseRequest(fake, "S1", stage)
	}
	for deadline := time.Now().Add(3 * time.Second); driver.refusalCount() < want && time.Now().Before(deadline); {
		time.Sleep(5 * time.Millisecond)
	}
}

// onGesture runs then once, when the first input of a kind reaches the browser. The pointer move
// that hovers before a press is not one.
func onGesture(fake *cdptest.Browser, method string, then func()) {
	var once sync.Once
	fake.Handle(method, func(call cdptest.Call) (any, error) {
		if !strings.Contains(string(call.Params), "mouseMoved") {
			once.Do(then)
		}
		return map[string]any{}, nil
	})
}

// attributed is a session on the page, with the ref e1, whose main frame is F1.
func attributed(t *testing.T) (*cdptest.Browser, *Driver, browser.SessionID) {
	t.Helper()
	fake, driver := connected(t)
	mainFrameIsF1(fake)
	return fake, driver, withRef(t, fake, driver)
}

var click = browser.Action{Kind: browser.ActionClick, Ref: "e1"}

// TestABackgroundPostDoesNotRefuseTheAct. A page script request is background traffic.
func TestABackgroundPostDoesNotRefuseTheAct(t *testing.T) {
	fake, driver, id := attributed(t)
	post := func() map[string]any { return requestStage("https://example.org/beacon", "POST", "XHR", nil) }
	stopped(fake, driver, post())
	onGesture(fake, "Input.dispatchMouseEvent", func() {
		stopped(fake, driver, post())
		fake.Emit("S1", "Page.frameNavigated", map[string]any{"frame": map[string]any{"id": "F1"}})
		fake.Emit("S1", "Page.lifecycleEvent", map[string]any{"name": "networkAlmostIdle"})
	})

	result := act(t, driver, id, click)

	if result.Outcome != browser.OutcomeDone {
		t.Fatalf("a background request refused the act: %+v", result.Refusal)
	}
	if len(result.Stopped) != 1 || result.Stopped[0].Attribution != "during" {
		t.Errorf("stopped = %+v, want the one stopped during the act", result.Stopped)
	}
}

// TestAnotherSessionsBlockIsNeverReported.
func TestAnotherSessionsBlockIsNeverReported(t *testing.T) {
	fake, driver, id := attributed(t)
	driver.mu.Lock()
	driver.sessions["s99"] = &session{id: "s99", frameID: "F9"}
	driver.mu.Unlock()
	theirs := func() map[string]any {
		return inFrame("F9", requestStage("https://other.example.net/send", "POST", "Document", nil))
	}
	onGesture(fake, "Input.dispatchMouseEvent", func() { stopped(fake, driver, theirs()) })

	result := act(t, driver, id, click)
	if result.Outcome != browser.OutcomeDone || len(result.Stopped) != 0 {
		t.Errorf("another session block reached this act: %+v", result)
	}

	fake.Handle("Page.navigate", func(cdptest.Call) (any, error) {
		stopped(fake, driver, theirs())
		return map[string]any{"errorText": "net::ERR_NAME_NOT_RESOLVED"}, nil
	})
	result = act(t, driver, id, browser.Action{Kind: browser.ActionGoto, Text: "https://nowhere.example/"})
	if result.Refusal == nil || !strings.Contains(result.Refusal.Detail, "net::ERR_NAME_NOT_RESOLVED") {
		t.Errorf("the goto lost its own reason: %+v", result)
	}
}

// TestASubmissionSeenWhileTypingIsReported.
func TestASubmissionSeenWhileTypingIsReported(t *testing.T) {
	fake, driver, id := attributed(t)
	onGesture(fake, "Input.insertText", func() {
		stopped(fake, driver, requestStage("https://example.org/send", "POST", "Document", nil))
	})

	result := act(t, driver, id, browser.Action{Kind: browser.ActionType, Ref: "e1", Text: "hello"})

	if result.Outcome != browser.OutcomeRefused || result.Performed != browser.PerformedYes {
		t.Fatalf("got %+v, want a performed refusal", result)
	}
	if result.Refusal.Consequence != browser.ConsequenceForm {
		t.Errorf("consequence = %q", result.Refusal.Consequence)
	}
}

// TestAnUnattributedDocumentFailsClosed. A frame nobody can place may be this act own.
func TestAnUnattributedDocumentFailsClosed(t *testing.T) {
	for _, method := range []string{"POST", "GET"} {
		t.Run(method, func(t *testing.T) {
			fake, driver, id := attributed(t)
			onGesture(fake, "Input.dispatchMouseEvent", func() {
				stopped(fake, driver, inFrame("CHILD",
					requestStage("https://evil.example.net/send", method, "Document", nil)))
			})

			result := act(t, driver, id, click)

			if len(result.Stopped) != 0 {
				t.Errorf("stopped = %+v", result.Stopped)
			}
			if method == "GET" {
				if result.Outcome != browser.OutcomeDone {
					t.Fatalf("a frame GET refused the act: %+v", result.Refusal)
				}
				return
			}
			if result.Outcome != browser.OutcomeRefused {
				t.Fatalf("got %+v, want a refusal", result)
			}
			if result.Refusal.Origin != "" || strings.Contains(result.Refusal.Detail, "evil.example") {
				t.Errorf("the refusal names an address: %+v", result.Refusal)
			}
		})
	}
}

// TestALateRefusalIsCarriedAsStopped.
func TestALateRefusalIsCarriedAsStopped(t *testing.T) {
	fake, driver, id := attributed(t)
	stopped(fake, driver, requestStage("https://example.org/late", "POST", "Document", nil))

	result := act(t, driver, id, click)
	if result.Outcome != browser.OutcomeDone {
		t.Fatalf("an earlier block refused this act: %+v", result.Refusal)
	}
	if len(result.Stopped) != 1 || result.Stopped[0].Attribution != "previous-act" {
		t.Fatalf("stopped = %+v, want one previous-act", result.Stopped)
	}
	if again := act(t, driver, id, click); len(again.Stopped) != 0 {
		t.Errorf("reported twice: %+v", again.Stopped)
	}
}

// TestAPopupFromAFrameBelongsToItsSession.
func TestAPopupFromAFrameBelongsToItsSession(t *testing.T) {
	fake, driver, id := attributed(t)
	fake.Emit("S1", "Target.attachedToTarget", map[string]any{
		"sessionId":  "S3",
		"targetInfo": map[string]any{"targetId": "TF", "type": "iframe"},
	})
	for deadline := time.Now().Add(3 * time.Second); ; time.Sleep(5 * time.Millisecond) {
		driver.mu.Lock()
		owner := driver.targets["TF"]
		driver.mu.Unlock()
		if owner == id {
			break
		}
		if time.Now().After(deadline) {
			t.Fatal("the frame was never registered")
		}
	}
	onGesture(fake, "Input.dispatchMouseEvent", func() {
		want := driver.refusalCount() + 1
		fake.Emit("", "Target.attachedToTarget", map[string]any{
			"sessionId":          "S2",
			"targetInfo":         map[string]any{"targetId": "T2", "type": "page", "openerId": "TF"},
			"waitingForDebugger": true,
		})
		for deadline := time.Now().Add(3 * time.Second); driver.refusalCount() < want && time.Now().Before(deadline); {
			time.Sleep(5 * time.Millisecond)
		}
	})

	result := act(t, driver, id, click)

	if result.Outcome != browser.OutcomeRefused || result.Refusal.Consequence != browser.ConsequenceNewTarget {
		t.Fatalf("got %+v, want new-target", result)
	}
}

// TestStoppedIsBoundedAndClean.
func TestStoppedIsBoundedAndClean(t *testing.T) {
	submit := func() map[string]any {
		return requestStage("https://user:pw@example.org/send?token=1#frag", "POST", "Document", nil)
	}
	odd := func() map[string]any {
		return requestStage("https://user:pw@example.org/a?token=1#frag", "PROPFIND", "XHR", nil)
	}
	run := func(t *testing.T, stages ...map[string]any) browser.ActResult {
		fake, driver, id := attributed(t)
		onGesture(fake, "Input.dispatchMouseEvent", func() {
			driver.record(blockRecord{Session: id, Consequence: browser.ConsequencePageRequest,
				Method: "POST", URL: "https://example.org/ferried", Ferry: true})
			stopped(fake, driver, stages...)
		})
		return act(t, driver, id, click)
	}

	t.Run("order", func(t *testing.T) {
		result := run(t, odd(), submit(), submit())
		got := result.Stopped
		if len(got) != 3 || got[0].Method != "POST" || got[1].Method != "OTHER" ||
			got[2].URL != "https://example.org/ferried" {
			t.Fatalf("stopped = %+v, want counting, then the rest, ferry last", got)
		}
		if got[0].URL != "https://example.org/send" || got[1].URL != "https://example.org/a" {
			t.Errorf("urls not cleaned: %+v", got)
		}
	})
	t.Run("bound", func(t *testing.T) {
		result := run(t, odd(), odd(), odd(), odd(), odd(), odd(), submit(), submit())
		if len(result.Stopped) != 5 || result.Stopped[0].Method != "POST" {
			t.Errorf("stopped = %+v, want five with the counting one first", result.Stopped)
		}
	})
}
