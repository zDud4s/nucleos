// §spec pilar-de-browser

package chrome

import (
	"context"
	"strings"
	"testing"
	"time"

	"nucleosbrowser/browser"
	"nucleosbrowser/cdp/cdptest"
	"nucleosbrowser/fence"
)

// refusedBy is the sentence Chromium writes to its own log when our CSP stops something.
func refusedBy(what, url, directive string) map[string]any {
	return map[string]any{"entry": map[string]any{
		"source": "security",
		"level":  "error",
		"text": "Refused to " + what + " '" + url + "' because it violates the following " +
			"Content Security Policy directive: \"" + directive + "\".",
	}}
}

// formActionDirective is the form-action clause exactly as the fence sends it. It is read from
// fence.Directives because `violation` matches the whole `directive value` pair: a literal here
// would keep passing after the policy changed.
func formActionDirective() string {
	for _, one := range strings.Split(fence.Directives, ";") {
		if trimmed := strings.TrimSpace(one); strings.HasPrefix(trimmed, "form-action") {
			return trimmed
		}
	}
	return "form-action"
}

func snapshotOf(t *testing.T, driver *Driver, id browser.SessionID) browser.Snapshot {
	t.Helper()
	snapshot, err := driver.Snapshot(context.Background(), id, browser.SnapshotRequest{})
	if err != nil {
		t.Fatalf("snapshot: %v", err)
	}
	return snapshot
}

// TestAPageThatCouldNotFetchItsContentSaysSoOnTheReading. `connect-src 'none'` is enforced in the
// renderer, so no request is made and the interception never pauses one; only the log entry says the
// empty shell is not the whole page.
func TestAPageThatCouldNotFetchItsContentSaysSoOnTheReading(t *testing.T) {
	fake, driver := connected(t)
	session := opened(t, driver)

	fake.Emit("S1", "Log.entryAdded",
		refusedBy("connect to", "https://api.example.org/items", "connect-src 'none'"))

	snapshot := snapshotOf(t, driver, session.ID)
	if snapshot.Blocked == nil {
		t.Fatal("the page could not fetch its own content and the reading did not say so")
	}
	if snapshot.Blocked.Count != 1 {
		t.Errorf("counted %d", snapshot.Blocked.Count)
	}
	if snapshot.Blocked.Consequence != browser.ConsequencePageRequest {
		t.Errorf("named %q", snapshot.Blocked.Consequence)
	}
	if snapshot.Blocked.Detail == "" || strings.Contains(snapshot.Blocked.Detail, "api.example.org") {
		t.Errorf("the detail must be said and carry nothing the page wrote: %q", snapshot.Blocked.Detail)
	}
}

// TestAPageLeftAloneSaysNothing. The field must be absent on an ordinary page, or the agent learns
// to skip it.
func TestAPageLeftAloneSaysNothing(t *testing.T) {
	_, driver := connected(t)
	session := opened(t, driver)

	if blocked := snapshotOf(t, driver, session.ID).Blocked; blocked != nil {
		t.Errorf("a page that tried nothing was reported as blocked: %+v", blocked)
	}
}

// TestAPolicyThisFenceDidNotSendIsNotAttributedToIt. A site's own CSP is the site's business;
// reporting it as ours would send the agent to "ask a person" when the page simply is like this.
func TestAPolicyThisFenceDidNotSendIsNotAttributedToIt(t *testing.T) {
	fake, driver := connected(t)
	session := opened(t, driver)

	fake.Emit("S1", "Log.entryAdded",
		refusedBy("load the script", "https://cdn.example.org/x.js", "script-src 'self'"))
	fake.Emit("S1", "Log.entryAdded",
		refusedBy("connect to", "https://api.example.org/items", "connect-src 'self'"))

	if blocked := snapshotOf(t, driver, session.ID).Blocked; blocked != nil {
		t.Errorf("a policy this fence never sent was charged to it: %+v", blocked)
	}
}

// TestABlockedWebSocketKeepsItsOwnName. `ws:` is refused by the proxy under this name and `wss:` is
// invisible to both other layers, so it reaches the agent only through here; one channel must not
// have two names.
func TestABlockedWebSocketKeepsItsOwnName(t *testing.T) {
	fake, driver := connected(t)
	session := opened(t, driver)

	fake.Emit("S1", "Log.entryAdded",
		refusedBy("connect to", "wss://live.example.org/feed", "connect-src 'none'"))

	blocked := snapshotOf(t, driver, session.ID).Blocked
	if blocked == nil {
		t.Fatal("a blocked socket was not reported at all")
	}
	if blocked.Consequence != browser.ConsequenceChannel {
		t.Errorf("a websocket came back as %q", blocked.Consequence)
	}
}

// TestAFormTheCSPStoppedReachesTheActThatCausedIt. A form submission is always caused by an act, so
// a form-action violation (a form aimed off the network, blob: in practice) is reported on the act
// and not on the reading. It is rare, hence a test of the ROUTE; the directive comes from the real
// policy (fence/csp.go).
func TestAFormTheCSPStoppedReachesTheActThatCausedIt(t *testing.T) {
	fake, driver := connected(t)
	id := withRef(t, fake, driver)
	// Reported on the release, as in a browser. Sent any earlier it races the act's first gesture,
	// and a block seen before that is not one the act can have caused.
	fake.Handle("Input.dispatchMouseEvent", func(call cdptest.Call) (any, error) {
		if strings.Contains(string(call.Params), "mouseReleased") {
			fake.Emit("S1", "Log.entryAdded",
				refusedBy("send form data to", "blob:https://example.org/9f2c", formActionDirective()))
		}
		return map[string]any{}, nil
	})

	result := act(t, driver, id, browser.Action{Kind: browser.ActionClick, Ref: "e1"})
	if result.Outcome != browser.OutcomeRefused {
		t.Fatal("a submission the fence stopped came back as done")
	}
	if result.Refusal.Consequence != browser.ConsequenceForm {
		t.Errorf("named %q rather than the consequence the fence already gave it", result.Refusal.Consequence)
	}

	// And on the reading too: everything stopped in this document counts there.
	if blocked := snapshotOf(t, driver, id).Blocked; blocked == nil || blocked.Count == 0 {
		t.Error("the form was not counted on the reading")
	}
}

// TestWhatTheLastPageBlockedIsNotCountedAgainstThisOne. The count says whether the reading is the
// whole page, so it must not carry over from the previous document.
func TestWhatTheLastPageBlockedIsNotCountedAgainstThisOne(t *testing.T) {
	fake, driver := connected(t)
	id := withRef(t, fake, driver)

	fake.Emit("S1", "Log.entryAdded",
		refusedBy("connect to", "https://api.example.org/items", "connect-src 'none'"))
	// Events are dispatched apart from replies, so a reading can come back before the entry is heard.
	for deadline := time.Now().Add(5 * time.Second); snapshotOf(t, driver, id).Blocked == nil; {
		if time.Now().After(deadline) {
			t.Fatal("nothing was recorded to begin with")
		}
		time.Sleep(10 * time.Millisecond)
	}
	// Re-minted: the snapshot replaced the ref table.
	giveRef(fake, driver.sessions[id], nodeKey{session: "S1", backend: 42})

	fake.Handle("Runtime.callFunctionOn", func(cdptest.Call) (any, error) {
		fake.Emit("S1", "Page.frameNavigated", map[string]any{"frame": map[string]any{"id": "F1"}})
		fake.Emit("S1", "Page.lifecycleEvent", map[string]any{"name": "networkAlmostIdle"})
		return reachable(), nil
	})
	if result := act(t, driver, id, browser.Action{Kind: browser.ActionClick, Ref: "e1"}); !result.Navigated {
		t.Fatal("the act did not navigate, so this proves nothing")
	}

	if blocked := snapshotOf(t, driver, id).Blocked; blocked != nil {
		t.Errorf("the previous document's count followed the session to a new page: %+v", blocked)
	}
}
