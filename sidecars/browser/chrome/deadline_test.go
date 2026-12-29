// §spec browser-accoes-fiaveis
package chrome

import (
	"context"
	"encoding/json"
	"strings"
	"testing"
	"time"

	"nucleosbrowser/browser"
	"nucleosbrowser/cdp/cdptest"
)

// TestAnActHasADeadline. A browser that stops answering comes back as a refusal that says whether
// the page was touched, never as an error.
func TestAnActHasADeadline(t *testing.T) {
	cases := []struct {
		name      string
		silent    string
		performed browser.Performed
	}{
		{"before any gesture", "DOM.resolveNode", browser.PerformedNo},
		{"with a gesture unanswered", "Input.insertText", browser.PerformedUnknown},
	}
	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			fake, driver := connected(t)
			id := withRef(t, fake, driver)
			release := make(chan struct{})
			t.Cleanup(func() { close(release) })
			fake.Handle(c.silent, func(cdptest.Call) (any, error) {
				<-release
				return map[string]any{}, nil
			})
			driver.actWithin = 300 * time.Millisecond

			result := act(t, driver, id, browser.Action{Kind: browser.ActionType, Ref: "e1", Text: "hello"})

			if result.Outcome != browser.OutcomeRefused || result.Refusal.Consequence != browser.ConsequenceActTimeout {
				t.Fatalf("not an act-timeout: %+v", result)
			}
			if result.Performed != c.performed || result.Refusal.Next != browser.NextSnapshot {
				t.Errorf("performed %q next %q, want %q and snapshot", result.Performed, result.Refusal.Next, c.performed)
			}
		})
	}
}

// TestAPageExceptionIsNotDone. A script that threw did nothing, whatever the call itself answered.
func TestAPageExceptionIsNotDone(t *testing.T) {
	fake, driver := connected(t)
	id := withRef(t, fake, driver)
	fake.Handle("Runtime.callFunctionOn", func(call cdptest.Call) (any, error) {
		if strings.Contains(string(call.Params), "scrollIntoView") {
			return map[string]any{"result": map[string]any{}, "exceptionDetails": map[string]any{"text": "Uncaught"}}, nil
		}
		return reachable(), nil
	})

	result, err := driver.Act(context.Background(), id, browser.Action{Kind: browser.ActionScroll, Ref: "e1"})
	if err == nil && result.Outcome == browser.OutcomeDone {
		t.Fatal("a scroll whose script threw was reported as done")
	}
}

// TestAFailedGotoSaysWhy.
func TestAFailedGotoSaysWhy(t *testing.T) {
	fake, driver := connected(t)
	id := opened(t, driver).ID
	fake.Handle("Page.navigate", func(cdptest.Call) (any, error) {
		return map[string]any{"errorText": "net::ERR_NAME_NOT_RESOLVED"}, nil
	})

	result := act(t, driver, id, browser.Action{Kind: browser.ActionGoto, Text: "https://nowhere.example/"})

	if result.Outcome != browser.OutcomeRefused {
		t.Fatalf("a goto that did not load was reported as done: %+v", result)
	}
	if result.Performed != browser.PerformedYes || result.Refusal.Next != browser.NextSnapshot {
		t.Errorf("performed %q next %q", result.Performed, result.Refusal.Next)
	}
	if !strings.Contains(result.Refusal.Detail, "net::ERR_NAME_NOT_RESOLVED") {
		t.Errorf("the detail does not say why: %q", result.Refusal.Detail)
	}
}

// TestEveryRefusalSaysWhatNext. Each refusal says whether the page was touched and what to do about
// it, and nothing the page wrote. Later slices add their rows here.
func TestEveryRefusalSaysWhatNext(t *testing.T) {
	const pageText = "We use cookies"
	cases := []struct {
		name   string
		action browser.Action
		next   browser.Next
	}{
		{"unknown verb", browser.Action{Kind: "dance"}, browser.NextNone},
		{"unknown key", browser.Action{Kind: browser.ActionPress, Text: "NoSuchKey"}, browser.NextNone},
		{"unknown direction", browser.Action{Kind: browser.ActionScroll, Text: "sideways"}, browser.NextNone},
		{"goto a scheme that is not a page", browser.Action{Kind: browser.ActionGoto, Text: "mailto:a@example.org"}, browser.NextNone},
		{"back with no history", browser.Action{Kind: browser.ActionBack}, browser.NextNone},
		{"missing ref", browser.Action{Kind: browser.ActionClick}, browser.NextSnapshot},
		{"ref never shown", browser.Action{Kind: browser.ActionClick, Ref: "e9"}, browser.NextSnapshot},
		{"covered", browser.Action{Kind: browser.ActionClick, Ref: "e1"}, browser.NextSnapshot},
		{"type under a layer", browser.Action{Kind: browser.ActionType, Ref: "e1", Text: "x"}, browser.NextSnapshot},
		{"select under a layer", browser.Action{Kind: browser.ActionSelect, Ref: "e1", Text: "x"}, browser.NextSnapshot},
		{"press under a layer", browser.Action{Kind: browser.ActionPress, Ref: "e1", Text: "Enter"}, browser.NextSnapshot},
		{"renamed since it was shown", browser.Action{Kind: browser.ActionClick, Ref: "e1"}, browser.NextSnapshot},
		{"disabled", browser.Action{Kind: browser.ActionClick, Ref: "e1"}, browser.NextSnapshot},
		{"never stops moving", browser.Action{Kind: browser.ActionClick, Ref: "e1"}, browser.NextSnapshot},
		{"type into what takes no text", browser.Action{Kind: browser.ActionType, Ref: "e1", Text: "x"}, browser.NextSnapshot},
		{"type into a read-only field", browser.Action{Kind: browser.ActionType, Ref: "e1", Text: "x"}, browser.NextSnapshot},
		{"type without focus", browser.Action{Kind: browser.ActionType, Ref: "e1", Text: "x"}, browser.NextSnapshot},
		{"select what is not a dropdown", browser.Action{Kind: browser.ActionSelect, Ref: "e1", Text: "x"}, browser.NextSnapshot},
	}
	answers := map[string]string{
		"type into what takes no text":  "not-editable",
		"type into a read-only field":   "read-only",
		"type without focus":            "no-focus",
		"select what is not a dropdown": "not-a-select:div",
	}
	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			fake, driver := connected(t)
			id := withRef(t, fake, driver)
			moved := 0
			fake.Handle("Runtime.callFunctionOn", func(call cdptest.Call) (any, error) {
				if c.name == "disabled" && strings.Contains(string(call.Params), "'disabled'") {
					return aimAnswer("disabled"), nil
				}
				var params struct {
					Function string `json:"functionDeclaration"`
				}
				if err := json.Unmarshal(call.Params, &params); err != nil {
					return nil, err
				}
				if answer := answers[c.name]; answer != "" &&
					(params.Function == prepareTypingScript || params.Function == chooseScript) {
					return aimAnswer(answer), nil
				}
				reached := false
				if c.name == "never stops moving" {
					moved += 50
					reached = true
				}
				payload, err := json.Marshal(map[string]any{
					"x": 10 + moved, "y": 10, "sized": true, "reached": reached, "on_top": pageText,
					"layered": strings.HasSuffix(c.name, "under a layer"),
				})
				return aimAnswer(string(payload)), err
			})
			if c.name == "renamed since it was shown" {
				driver.mu.Lock()
				driver.sessions[id].emitted["e1"] = browser.Element{Ref: "e1", Role: "button", Name: pageText}
				driver.mu.Unlock()
			}

			result := act(t, driver, id, c.action)

			if result.Outcome != browser.OutcomeRefused {
				t.Fatalf("not refused: %+v", result)
			}
			if result.Performed != browser.PerformedNo || result.Refusal.Next != c.next {
				t.Errorf("performed %q next %q, want no and %q", result.Performed, result.Refusal.Next, c.next)
			}
			if result.Refusal.Detail == "" || strings.Contains(result.Refusal.Detail, pageText) {
				t.Errorf("detail: %q", result.Refusal.Detail)
			}
			if c.name == "covered" || strings.HasSuffix(c.name, "under a layer") {
				const sentence = "something is on top of the page; take a snapshot, deal with what `overlay`" +
					" lists, take a new snapshot, then repeat the action"
				if result.Refusal.Detail != sentence {
					t.Errorf("detail = %q, want the fixed sentence", result.Refusal.Detail)
				}
				if n := countCalls(fake, "Input.insertText") + countCalls(fake, "Input.dispatchKeyEvent"); n != 0 {
					t.Errorf("%d input events were sent under a layer", n)
				}
			}
		})
	}

	// What the fence stopped under a click: the page was touched, and each says where to go next.
	document := func(method, url string) map[string]any { return requestStage(url, method, "Document", nil) }
	download := document("GET", "https://example.org/report.pdf")
	download["responseStatusCode"] = 200
	download["responseHeaders"] = []any{map[string]any{"name": "Content-Disposition", "value": "attachment"}}
	blocks := []struct {
		name  string
		stage map[string]any
		next  browser.Next
	}{
		{"a submission", document("POST", "https://example.org/send"), browser.NextSnapshot},
		{"another method", document("DELETE", "https://example.org/item"), browser.NextSnapshot},
		{"a navigation off the allowlist", document("GET", "https://evil.example.net/"), browser.NextSnapshot},
		{"a download", download, browser.NextHandoff},
	}
	for _, c := range blocks {
		t.Run(c.name, func(t *testing.T) {
			fake, driver, id := attributed(t)
			onGesture(fake, "Input.dispatchMouseEvent", func() { stopped(fake, driver, c.stage) })

			result := act(t, driver, id, click)

			if result.Outcome != browser.OutcomeRefused {
				t.Fatalf("not refused: %+v", result)
			}
			if result.Performed != browser.PerformedYes || result.Refusal.Next != c.next {
				t.Errorf("performed %q next %q, want yes and %q", result.Performed, result.Refusal.Next, c.next)
			}
			if result.Refusal.Detail == "" || strings.Contains(result.Refusal.Detail, "example") {
				t.Errorf("detail: %q", result.Refusal.Detail)
			}
		})
	}
}

// TestTheIdleClockWaitsForTheVerb. An owner tab is not dropped in the middle of a verb, not even
// when a shorter one finishes and restarts the clock while the long one is still running.
func TestTheIdleClockWaitsForTheVerb(t *testing.T) {
	fake, driver := ownerFake(t, "page")
	driver.SetOwnerTimings(100*time.Millisecond, 0)
	session, _, err := driver.AttachOwner(context.Background(), "TE1")
	if err != nil {
		t.Fatalf("attach: %v", err)
	}
	driver.mu.Lock()
	entry := driver.sessions[session.ID]
	giveRef(fake, entry, nodeKey{session: entry.cdp, backend: 42})
	driver.mu.Unlock()
	fake.Handle("DOM.resolveNode", func(cdptest.Call) (any, error) {
		return map[string]any{"object": map[string]any{"objectId": "O1"}}, nil
	})
	fake.Handle("Runtime.callFunctionOn", pageAnswers)
	pressed := make(chan struct{}, 1)
	fake.Handle("Input.insertText", func(cdptest.Call) (any, error) {
		pressed <- struct{}{}
		time.Sleep(300 * time.Millisecond)
		return map[string]any{}, nil
	})
	midway := make(chan struct{})
	go func() {
		defer close(midway)
		<-pressed
		_, _ = driver.Screenshot(context.Background(), session.ID)
	}()

	result := act(t, driver, session.ID, browser.Action{Kind: browser.ActionType, Ref: "e1", Text: "hello"})
	<-midway

	if result.Outcome != browser.OutcomeDone {
		t.Fatalf("refused: %+v", result.Refusal)
	}
	if _, err := driver.OwnerNavigations(context.Background(), session.ID, 0); err != nil {
		t.Errorf("the tab was dropped under a running verb: %v", err)
	}
}
