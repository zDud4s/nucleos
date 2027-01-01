// §spec agente-nas-abas-do-dono

package chrome

import (
	"context"
	"encoding/json"
	"errors"
	"slices"
	"strings"
	"testing"
	"time"

	"nucleosbrowser/browser"
	"nucleosbrowser/cdp"
	"nucleosbrowser/cdp/cdptest"
)

// ownerFake is a browser with one owner tab: TE1, a page on https://app.example.org, main frame F1.
func ownerFake(t *testing.T, tabType string) (*cdptest.Browser, *Driver) {
	t.Helper()
	fake, conn := dial(t)
	fake.Handle("Target.attachToTarget", func(cdptest.Call) (any, error) {
		return map[string]any{"sessionId": "SE1"}, nil
	})
	fake.Handle("Target.getTargetInfo", func(cdptest.Call) (any, error) {
		return map[string]any{"targetInfo": map[string]any{
			"targetId": "TE1", "type": tabType, "url": "https://app.example.org/inbox", "title": "Inbox",
		}}, nil
	})
	fake.Handle("Page.getFrameTree", func(cdptest.Call) (any, error) {
		return map[string]any{"frameTree": map[string]any{"frame": map[string]any{"id": "F1"}}}, nil
	})
	driver, err := ConnectOwner(context.Background(), conn)
	if err != nil {
		t.Fatalf("connect owner: %v", err)
	}
	return fake, driver
}

func attachedOwner(t *testing.T) (*cdptest.Browser, *Driver, browser.SessionID) {
	t.Helper()
	fake, driver := ownerFake(t, "page")
	session, site, err := driver.AttachOwner(context.Background(), "TE1")
	if err != nil {
		t.Fatalf("attach: %v", err)
	}
	if site != "example.org" {
		t.Fatalf("site = %q, want example.org", site)
	}
	return fake, driver, session.ID
}

// pause emits a Fetch.requestPaused on the tab's session.
func pause(fake *cdptest.Browser, requestID, url, frame, resourceType string) {
	fake.Emit("SE1", "Fetch.requestPaused", map[string]any{
		"requestId":    requestID,
		"request":      map[string]any{"url": url, "method": "GET"},
		"frameId":      frame,
		"resourceType": resourceType,
	})
}

// callOn waits for a call of method carrying requestID and returns it.
func callOn(t *testing.T, fake *cdptest.Browser, method, requestID string) cdptest.Call {
	t.Helper()
	deadline := time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) {
		for _, call := range fake.Calls() {
			if call.Method != method {
				continue
			}
			var params struct {
				RequestID string `json:"requestId"`
			}
			_ = json.Unmarshal(call.Params, &params)
			if params.RequestID == requestID {
				return call
			}
		}
		time.Sleep(5 * time.Millisecond)
	}
	t.Fatalf("no %s for %s; calls: %v", method, requestID, fake.Methods())
	return cdptest.Call{}
}

func neverAnswered(t *testing.T, fake *cdptest.Browser, requestID string) {
	t.Helper()
	time.Sleep(150 * time.Millisecond)
	for _, call := range fake.Calls() {
		if call.Method != "Fetch.failRequest" && call.Method != "Fetch.continueRequest" {
			continue
		}
		var params struct {
			RequestID string `json:"requestId"`
		}
		_ = json.Unmarshal(call.Params, &params)
		if params.RequestID == requestID {
			t.Fatalf("%s answered %s, want it held", call.Method, requestID)
		}
	}
}

func nextNavigation(t *testing.T, driver *Driver, id browser.SessionID) browser.SuspendedNavigation {
	t.Helper()
	out, err := driver.OwnerNavigations(context.Background(), id, 3*time.Second)
	if err != nil || len(out) != 1 {
		t.Fatalf("navigations = %v, %v; want one", out, err)
	}
	return out[0]
}

func TestOwnerAttachUsesTheTabsOwnSessionAndNavigatesNowhere(t *testing.T) {
	fake, _, _ := attachedOwner(t)
	methods := fake.Methods()
	for _, forbidden := range []string{"Target.createTarget", "Target.setAutoAttach", "Page.navigate", "Target.closeTarget"} {
		if slices.Contains(methods, forbidden) {
			t.Errorf("%s was sent: %v", forbidden, methods)
		}
	}
	for _, call := range fake.Calls() {
		if call.Method == "Fetch.enable" && call.Session != "SE1" {
			t.Errorf("Fetch.enable on session %q, want the tab's SE1", call.Session)
		}
	}
	if fake.IndexOf("Fetch.enable") < 0 {
		t.Fatal("navigations are not held")
	}
}

func TestOwnerFetchIsScopedToDocuments(t *testing.T) {
	fake, _, _ := attachedOwner(t)
	for _, call := range fake.Calls() {
		if call.Method != "Fetch.enable" {
			continue
		}
		var params struct {
			Patterns []struct {
				ResourceType string `json:"resourceType"`
				RequestStage string `json:"requestStage"`
			} `json:"patterns"`
		}
		if err := json.Unmarshal(call.Params, &params); err != nil || len(params.Patterns) != 1 {
			t.Fatalf("patterns = %s", call.Params)
		}
		if params.Patterns[0].ResourceType != "Document" || params.Patterns[0].RequestStage != "Request" {
			t.Errorf("pattern = %+v, want Document at Request", params.Patterns[0])
		}
	}
}

func TestOwnerAttachRefusesANonPageTarget(t *testing.T) {
	fake, driver := ownerFake(t, "service_worker")
	_, _, err := driver.AttachOwner(context.Background(), "TE1")
	if !errors.Is(err, browser.ErrNoSuchTarget) {
		t.Fatalf("err = %v, want ErrNoSuchTarget", err)
	}
	if slices.Contains(fake.Methods(), "Target.attachToTarget") {
		t.Error("attached to a target that is not a page")
	}
}

func TestOwnerAttachIsOnePerDriver(t *testing.T) {
	_, driver, _ := attachedOwner(t)
	if _, _, err := driver.AttachOwner(context.Background(), "TE1"); !errors.Is(err, browser.ErrTabBusy) {
		t.Fatalf("second attach err = %v, want ErrTabBusy", err)
	}
}

func TestOwnerAttachFailsClosedWithoutAMainFrame(t *testing.T) {
	fake, driver := ownerFake(t, "page")
	fake.Handle("Page.getFrameTree", func(cdptest.Call) (any, error) {
		return nil, errors.New("no frame tree")
	})
	_, _, err := driver.AttachOwner(context.Background(), "TE1")
	if !errors.Is(err, browser.ErrFenceNotAttached) {
		t.Fatalf("err = %v, want ErrFenceNotAttached", err)
	}
	if fake.IndexOf("Target.detachFromTarget") < 0 {
		t.Error("the half-attached tab was not let go")
	}
}

func TestOwnerConnectionRefusesWhatItMustNeverSend(t *testing.T) {
	fake, driver := ownerFake(t, "page")
	for _, method := range []string{
		"Target.createTarget", "Storage.getCookies", "Storage.clearDataForOrigin",
		"Network.getCookies", "Network.getAllCookies",
	} {
		_, err := driver.conn.Call(context.Background(), "SE1", method, nil)
		if !errors.Is(err, cdp.ErrMethodRefused) {
			t.Errorf("%s: err = %v, want ErrMethodRefused", method, err)
		}
		if slices.Contains(fake.Methods(), method) {
			t.Errorf("%s reached the browser", method)
		}
	}
}

func TestOwnerTabHasNoUploadVerb(t *testing.T) {
	_, driver, id := attachedOwner(t)
	result, err := driver.Act(context.Background(), id, browser.Action{Kind: browser.ActionUpload, Ref: "e1"})
	if err != nil {
		t.Fatalf("upload: %v", err)
	}
	if result.Refusal == nil || result.Refusal.Consequence != browser.ConsequenceNotApplicable {
		t.Fatalf("upload result = %+v, want a not-applicable refusal", result)
	}
}

func TestOwnerCloseDetachesWithoutClosingTheTab(t *testing.T) {
	fake, driver, id := attachedOwner(t)
	if err := driver.Close(context.Background(), id); err != nil {
		t.Fatalf("close: %v", err)
	}
	if slices.Contains(fake.Methods(), "Target.closeTarget") {
		t.Fatal("the owner's tab was closed")
	}
	if fake.IndexOf("Target.detachFromTarget") < 0 || fake.IndexOf("Fetch.disable") < 0 {
		t.Fatalf("not detached: %v", fake.Methods())
	}
	if _, err := driver.OwnerNavigations(context.Background(), id, 0); !errors.Is(err, browser.ErrNoSuchSession) {
		t.Errorf("session survives its close: %v", err)
	}
}

func TestOwnerIdleDetaches(t *testing.T) {
	fake, driver := ownerFake(t, "page")
	driver.SetOwnerTimings(60*time.Millisecond, 0)
	gone := make(chan browser.SessionID, 1)
	driver.OnEmbeddedGone(func(id browser.SessionID) { gone <- id })
	session, _, err := driver.AttachOwner(context.Background(), "TE1")
	if err != nil {
		t.Fatalf("attach: %v", err)
	}
	select {
	case id := <-gone:
		if id != session.ID {
			t.Errorf("gone %q, want %q", id, session.ID)
		}
	case <-time.After(3 * time.Second):
		t.Fatal("no idle detach")
	}
	if fake.IndexOf("Target.detachFromTarget") < 0 {
		t.Error("idle detach did not detach")
	}
	if slices.Contains(fake.Methods(), "Target.closeTarget") {
		t.Error("idle detach closed the tab")
	}
}

func TestOwnerVerbsKeepTheSessionAlive(t *testing.T) {
	_, driver := ownerFake(t, "page")
	driver.SetOwnerTimings(150*time.Millisecond, 0)
	session, _, err := driver.AttachOwner(context.Background(), "TE1")
	if err != nil {
		t.Fatalf("attach: %v", err)
	}
	for range 6 {
		time.Sleep(50 * time.Millisecond)
		if _, err := driver.lookup(session.ID); err != nil {
			t.Fatalf("a busy session detached: %v", err)
		}
	}
}

func TestOwnerSameSiteMainFrameNavigationContinues(t *testing.T) {
	fake, _, _ := attachedOwner(t)
	pause(fake, "r1", "https://www.example.org/next", "F1", "Document")
	callOn(t, fake, "Fetch.continueRequest", "r1")
}

func TestOwnerSubResourcesAreUntouched(t *testing.T) {
	fake, driver, id := attachedOwner(t)
	pause(fake, "r1", "https://evil.test/x.js", "F1", "Script")
	callOn(t, fake, "Fetch.continueRequest", "r1")
	if out, _ := driver.OwnerNavigations(context.Background(), id, 0); len(out) != 0 {
		t.Errorf("a sub-resource was suspended: %v", out)
	}
}

func TestOwnerIframeDocumentIsUntouched(t *testing.T) {
	fake, driver, id := attachedOwner(t)
	pause(fake, "r1", "https://ads.test/frame", "F2", "Document")
	callOn(t, fake, "Fetch.continueRequest", "r1")
	if out, _ := driver.OwnerNavigations(context.Background(), id, 0); len(out) != 0 {
		t.Errorf("an iframe was suspended: %v", out)
	}
}

func TestOwnerCrossSiteNavigationIsHeldThenAllowed(t *testing.T) {
	fake, driver, id := attachedOwner(t)
	pause(fake, "r1", "https://bank.test/login", "F1", "Document")
	nav := nextNavigation(t, driver, id)
	if nav.URL != "https://bank.test/login" || nav.Site != "bank.test" || nav.SessionID != id {
		t.Fatalf("suspended = %+v", nav)
	}
	neverAnswered(t, fake, "r1")

	if err := driver.AnswerOwnerNavigation(context.Background(), id, nav.ID, true); err != nil {
		t.Fatalf("answer: %v", err)
	}
	callOn(t, fake, "Fetch.continueRequest", "r1")

	// The site is authorized now: the next one goes straight through.
	pause(fake, "r2", "https://bank.test/account", "F1", "Document")
	callOn(t, fake, "Fetch.continueRequest", "r2")
}

func TestOwnerCrossSiteNavigationDenied(t *testing.T) {
	fake, driver, id := attachedOwner(t)
	pause(fake, "r1", "https://bank.test/login", "F1", "Document")
	nav := nextNavigation(t, driver, id)
	if err := driver.AnswerOwnerNavigation(context.Background(), id, nav.ID, false); err != nil {
		t.Fatalf("answer: %v", err)
	}
	callOn(t, fake, "Fetch.failRequest", "r1")

	// A deny authorizes nothing: asking again suspends again.
	pause(fake, "r2", "https://bank.test/login", "F1", "Document")
	nextNavigation(t, driver, id)
}

func TestOwnerCrossSiteDeniedWithoutAnAuthorizationCallback(t *testing.T) {
	fake, driver, id := attachedOwner(t)
	driver.owner.authorize = false
	pause(fake, "r1", "https://bank.test/login", "F1", "Document")
	callOn(t, fake, "Fetch.failRequest", "r1")
	if out, _ := driver.OwnerNavigations(context.Background(), id, 0); len(out) != 0 {
		t.Errorf("a navigation was queued with nobody to answer: %v", out)
	}
}

func TestOwnerHeldNavigationTimesOutDenied(t *testing.T) {
	fake, driver := ownerFake(t, "page")
	driver.SetOwnerTimings(0, 80*time.Millisecond)
	if _, _, err := driver.AttachOwner(context.Background(), "TE1"); err != nil {
		t.Fatalf("attach: %v", err)
	}
	pause(fake, "r1", "https://bank.test/login", "F1", "Document")
	callOn(t, fake, "Fetch.failRequest", "r1")
}

func TestOwnerDetachFailsEveryHeldNavigation(t *testing.T) {
	fake, driver, id := attachedOwner(t)
	pause(fake, "r1", "https://bank.test/login", "F1", "Document")
	nextNavigation(t, driver, id)
	if err := driver.Close(context.Background(), id); err != nil {
		t.Fatalf("close: %v", err)
	}
	callOn(t, fake, "Fetch.failRequest", "r1")
	if fake.IndexOf("Fetch.disable") < 0 {
		t.Error("interception was not lifted")
	}
}

func TestOwnerAuthorizedSitesExtendAndReleaseHeldNavigations(t *testing.T) {
	fake, driver, id := attachedOwner(t)
	pause(fake, "r1", "https://bank.test/login", "F1", "Document")
	nextNavigation(t, driver, id)
	if err := driver.AuthorizeOwnerSites(context.Background(), id, []string{"bank.test", "news.test"}); err != nil {
		t.Fatalf("authorize: %v", err)
	}
	callOn(t, fake, "Fetch.continueRequest", "r1")
	pause(fake, "r2", "https://www.news.test/a", "F1", "Document")
	callOn(t, fake, "Fetch.continueRequest", "r2")
}

func TestOwnerAnswerOfAnUnknownNavigation(t *testing.T) {
	_, driver, id := attachedOwner(t)
	if err := driver.AnswerOwnerNavigation(context.Background(), id, "n99", true); !errors.Is(err, browser.ErrNoSuchNavigation) {
		t.Fatalf("err = %v, want ErrNoSuchNavigation", err)
	}
	if err := driver.AnswerOwnerNavigation(context.Background(), "s99", "n1", true); !errors.Is(err, browser.ErrNoSuchSession) {
		t.Fatalf("err = %v, want ErrNoSuchSession", err)
	}
}

func TestOwnerNavigationsLongPollWakesOnArrival(t *testing.T) {
	fake, driver, id := attachedOwner(t)
	result := make(chan []browser.SuspendedNavigation, 1)
	go func() {
		out, _ := driver.OwnerNavigations(context.Background(), id, 5*time.Second)
		result <- out
	}()
	time.Sleep(50 * time.Millisecond)
	pause(fake, "r1", "https://bank.test/login", "F1", "Document")
	select {
	case out := <-result:
		if len(out) != 1 || out[0].Site != "bank.test" {
			t.Fatalf("poll = %v", out)
		}
	case <-time.After(3 * time.Second):
		t.Fatal("the long poll did not wake")
	}
}

func TestOwnerNavigationsPollTimesOutEmpty(t *testing.T) {
	_, driver, id := attachedOwner(t)
	out, err := driver.OwnerNavigations(context.Background(), id, 30*time.Millisecond)
	if err != nil || out == nil || len(out) != 0 {
		t.Fatalf("poll = %v, %v; want an empty list", out, err)
	}
}

func TestOwnerMarkedHumanRefusesVerbsButStillDetaches(t *testing.T) {
	fake, driver, id := attachedOwner(t)
	if err := driver.MarkOwnerHuman(context.Background(), id); err != nil {
		t.Fatalf("mark human: %v", err)
	}
	if _, err := driver.Snapshot(context.Background(), id, browser.SnapshotRequest{}); !errors.Is(err, browser.ErrPersonIsDriving) {
		t.Errorf("snapshot after mark = %v, want ErrPersonIsDriving", err)
	}
	if _, err := driver.Act(context.Background(), id, browser.Action{Kind: browser.ActionClick, Ref: "e1"}); !errors.Is(err, browser.ErrPersonIsDriving) {
		t.Errorf("act after mark = %v, want ErrPersonIsDriving", err)
	}
	if fake.IndexOf("Target.detachFromTarget") >= 0 {
		t.Fatal("marking human detached the tab")
	}
	if err := driver.Close(context.Background(), id); err != nil {
		t.Fatalf("close after mark: %v", err)
	}
	if fake.IndexOf("Target.detachFromTarget") < 0 {
		t.Fatalf("not detached: %v", fake.Methods())
	}
}

func TestNonOwnerDriverRefusesOwnerCalls(t *testing.T) {
	_, conn := dial(t)
	driver := newDriver(conn, projectPolicy())
	if _, _, err := driver.AttachOwner(context.Background(), "TE1"); err == nil {
		t.Error("a non-owner driver attached to an owner tab")
	}
	if err := driver.AnswerOwnerNavigation(context.Background(), "s1", "n1", true); !errors.Is(err, browser.ErrNotOwnerSession) {
		t.Errorf("err = %v, want ErrNotOwnerSession", err)
	}
}

// ownerWithRef is an owner tab whose snapshot showed one button, e1.
func ownerWithRef(t *testing.T) (*cdptest.Browser, *Driver, browser.SessionID) {
	t.Helper()
	fake, driver, id := attachedOwner(t)
	driver.settleWithin = 30 * time.Millisecond
	driver.mu.Lock()
	giveRef(fake, driver.sessions[id], nodeKey{session: "SE1", backend: 42})
	driver.mu.Unlock()
	fake.Handle("DOM.resolveNode", func(cdptest.Call) (any, error) {
		return map[string]any{"object": map[string]any{"objectId": "O1"}}, nil
	})
	fake.Handle("Runtime.callFunctionOn", pageAnswers)
	return fake, driver, id
}

func TestOwnerTabRefusesAChangedRef(t *testing.T) {
	fake, driver, id := ownerWithRef(t)
	fake.Handle("Accessibility.getFullAXTree", func(cdptest.Call) (any, error) {
		return map[string]any{"nodes": []any{map[string]any{
			"nodeId": "1", "backendDOMNodeId": 42,
			"role": map[string]any{"value": "button"}, "name": map[string]any{"value": "Delete Bob"},
		}}}, nil
	})
	result := act(t, driver, id, browser.Action{Kind: browser.ActionClick, Ref: "e1"})
	if result.Refusal == nil || result.Refusal.Consequence != browser.ConsequenceStaleRef {
		t.Fatalf("result = %+v, want a stale ref", result)
	}
	if sent := mouseEvents(fake); len(sent) != 0 {
		t.Errorf("%d mouse events were sent", len(sent))
	}
}

// The walk through shadow roots and slots runs in the page (the gate proves it there); what is
// proved here is that an owner tab asks that same question and clicks where it says.
func TestOwnerTabClicksAShadowButton(t *testing.T) {
	fake, driver, id := ownerWithRef(t)
	scriptAim(fake, `{"x":10,"y":10,"sized":true,"reached":true}`)
	result := act(t, driver, id, browser.Action{Kind: browser.ActionClick, Ref: "e1"})
	if result.Outcome != browser.OutcomeDone {
		t.Fatalf("refused: %+v", result.Refusal)
	}
	if sent := mouseEvents(fake); len(sent) != 3 {
		t.Errorf("%d mouse events, want 3", len(sent))
	}
}

func TestOwnerTabRefusesADisabledControl(t *testing.T) {
	fake, driver, id := ownerWithRef(t)
	fake.Handle("Runtime.callFunctionOn", func(call cdptest.Call) (any, error) {
		if strings.Contains(string(call.Params), "'enabled'") {
			return aimAnswer("disabled"), nil
		}
		return pageAnswers(call)
	})
	result := act(t, driver, id, browser.Action{Kind: browser.ActionClick, Ref: "e1"})
	if result.Outcome != browser.OutcomeRefused || result.Performed != browser.PerformedNo {
		t.Fatalf("result = %+v, want refused with nothing performed", result)
	}
	if sent := mouseEvents(fake); len(sent) != 0 {
		t.Errorf("%d mouse events were sent", len(sent))
	}
}

func TestOwnerTabPopupStillOpens(t *testing.T) {
	fake, driver, id := ownerWithRef(t)
	fake.Handle("Input.dispatchMouseEvent", func(call cdptest.Call) (any, error) {
		if strings.Contains(string(call.Params), "mouseReleased") {
			fake.Emit("SE1", "Page.windowOpen", map[string]any{"url": "https://popup.test/"})
		}
		return nil, nil
	})
	result := act(t, driver, id, browser.Action{Kind: browser.ActionClick, Ref: "e1"})
	if result.Outcome != browser.OutcomeDone {
		t.Fatalf("a click that opens a window was refused: %+v", result.Refusal)
	}
	if slices.Contains(fake.Methods(), "Target.closeTarget") {
		t.Errorf("the window was closed: %v", fake.Methods())
	}
}
