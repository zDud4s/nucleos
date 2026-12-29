package chrome

import (
	"encoding/json"
	"strings"
	"testing"

	"nucleosbrowser/browser"
	"nucleosbrowser/cdp/cdptest"
)

// aimAnswer is what the page says about where a click would land, for a test that needs to say
// something other than "it is right there and nothing is on top of it".
func aimAnswer(payload string) map[string]any {
	return map[string]any{"result": map[string]any{"type": "string", "value": payload}}
}

// mouseEvents is every Input.dispatchMouseEvent the driver sent, in order. The ORDER is half the
// claim: a press before the move is a press with no hover in front of it.
func mouseEvents(fake *cdptest.Browser) []map[string]any {
	var sent []map[string]any
	for _, call := range fake.Calls() {
		if call.Method != "Input.dispatchMouseEvent" {
			continue
		}
		var params map[string]any
		if err := json.Unmarshal(call.Params, &params); err != nil {
			continue
		}
		sent = append(sent, params)
	}
	return sent
}

// TestAClickMovesThePointerBeforeItPresses. Menus, dropdowns and popovers open on pointerdown or
// mousedown rather than on click, so the click must go through the browser's input pipeline: a move
// (which fires mouseover, hence hover menus), then a press and a release.
func TestAClickMovesThePointerBeforeItPresses(t *testing.T) {
	fake, driver := connected(t)
	id := withRef(t, fake, driver)
	fake.Handle("Runtime.callFunctionOn", func(cdptest.Call) (any, error) {
		return aimAnswer(`{"x":120,"y":48,"sized":true,"reached":true,"on_top":""}`), nil
	})

	if result := act(t, driver, id, browser.Action{Kind: browser.ActionClick, Ref: "e1"}); result.Outcome != browser.OutcomeDone {
		t.Fatalf("an ordinary click was refused: %+v", result.Refusal)
	}

	sent := mouseEvents(fake)
	if len(sent) != 3 {
		t.Fatalf("the click sent %d mouse events; a page hears a move, a press and a release", len(sent))
	}
	for i, want := range []string{"mouseMoved", "mousePressed", "mouseReleased"} {
		if sent[i]["type"] != want {
			t.Errorf("event %d was %v, want %s", i, sent[i]["type"], want)
		}
		if sent[i]["x"] != 120.0 || sent[i]["y"] != 48.0 {
			t.Errorf("event %d landed at %v,%v rather than where the element is", i, sent[i]["x"], sent[i]["y"])
		}
	}
}

// TestSomethingOnTopOfAnElementIsSaidRatherThanClickedThrough. A real mouse event lands at a POINT,
// so what is drawn over the element (a consent banner) is named in the refusal, and the agent can
// dismiss it instead of re-clicking a button that did nothing.
func TestSomethingOnTopOfAnElementIsSaidRatherThanClickedThrough(t *testing.T) {
	fake, driver := connected(t)
	id := withRef(t, fake, driver)
	fake.Handle("Runtime.callFunctionOn", func(cdptest.Call) (any, error) {
		return aimAnswer(`{"x":10,"y":10,"sized":true,"reached":false,"on_top":"div \"We use cookies\""}`), nil
	})

	result := act(t, driver, id, browser.Action{Kind: browser.ActionClick, Ref: "e1"})
	if result.Outcome != browser.OutcomeRefused {
		t.Fatalf("a click through a banner came back as %q", result.Outcome)
	}
	if !strings.Contains(result.Refusal.Detail, "something is on top of the page") ||
		strings.Contains(result.Refusal.Detail, "We use cookies") {
		t.Errorf("the refusal must say something is in the way, without quoting the page: %q",
			result.Refusal.Detail)
	}
	if sent := mouseEvents(fake); len(sent) != 0 {
		t.Errorf("%d mouse events were sent at a point that is not the element", len(sent))
	}
}

// TestAnElementWithNoSizeIsNotClicked. A collapsed or display:none element has nowhere to click;
// saying so points at the real next move, opening whatever holds it.
func TestAnElementWithNoSizeIsNotClicked(t *testing.T) {
	fake, driver := connected(t)
	id := withRef(t, fake, driver)
	fake.Handle("Runtime.callFunctionOn", func(cdptest.Call) (any, error) {
		return aimAnswer(`{"x":0,"y":0,"sized":false,"reached":false,"on_top":"nothing at all"}`), nil
	})

	result := act(t, driver, id, browser.Action{Kind: browser.ActionClick, Ref: "e1"})
	if result.Outcome != browser.OutcomeRefused {
		t.Fatalf("a click on something with no size came back as %q", result.Outcome)
	}
	if !strings.Contains(result.Refusal.Detail, "no size") {
		t.Errorf("the refusal does not say what is wrong: %q", result.Refusal.Detail)
	}
	if sent := mouseEvents(fake); len(sent) != 0 {
		t.Errorf("%d mouse events were sent at an element that is not on the page", len(sent))
	}
}

// TestActRefusesAClickInThePanelStrip. The panel covers the right edge of a visible window: 360 css
// pixels, 28 when collapsed. A click there would land on the panel and not on the page, so it is
// refused by name before anything is sent, and the strip's width follows the panel's own state.
func TestActRefusesAClickInThePanelStrip(t *testing.T) {
	fake, driver, _ := visiblePersonDriver(t)
	id := opened(t, driver).ID
	driver.mu.Lock()
	entry := driver.sessions[id]
	giveRef(fake, entry, nodeKey{session: entry.cdp, backend: 42})
	panel := entry.panel
	driver.mu.Unlock()
	if panel == nil {
		t.Fatal("a visible session has no panel state")
	}
	fake.Handle("DOM.resolveNode", func(cdptest.Call) (any, error) {
		return map[string]any{"object": map[string]any{"objectId": "O1"}}, nil
	})
	fake.Handle("Page.getLayoutMetrics", func(cdptest.Call) (any, error) {
		return map[string]any{"cssVisualViewport": map[string]any{"clientWidth": 1000, "clientHeight": 800}}, nil
	})
	fake.Handle("Runtime.callFunctionOn", func(cdptest.Call) (any, error) {
		return aimAnswer(`{"x":900,"y":48,"sized":true,"reached":true,"on_top":""}`), nil
	})

	// 900 >= 1000-360: inside the open panel.
	result := act(t, driver, id, browser.Action{Kind: browser.ActionClick, Ref: "e1"})
	if result.Outcome != browser.OutcomeRefused || result.Refusal == nil {
		t.Fatalf("a click under the open panel came back as %q", result.Outcome)
	}
	if result.Refusal.Consequence != browser.ConsequenceNotApplicable {
		t.Errorf("the consequence is %q, want not-applicable", result.Refusal.Consequence)
	}
	if !strings.Contains(result.Refusal.Detail, "the browser panel covers that point") {
		t.Errorf("the refusal does not name the panel: %q", result.Refusal.Detail)
	}
	if sent := mouseEvents(fake); len(sent) != 0 {
		t.Fatalf("%d mouse events were sent into the panel strip", len(sent))
	}

	// Collapsed, the strip is 28 wide and 900 < 1000-28 is the page again.
	panel.mu.Lock()
	panel.collapsed = true
	panel.mu.Unlock()
	if result := act(t, driver, id, browser.Action{Kind: browser.ActionClick, Ref: "e1"}); result.Outcome != browser.OutcomeDone {
		t.Fatalf("a click left of the collapsed strip was refused: %+v", result.Refusal)
	}
	if sent := mouseEvents(fake); len(sent) != 3 {
		t.Errorf("the click sent %d mouse events, want 3", len(sent))
	}
}
