package chrome

import (
	"context"
	"strings"
	"testing"

	"nucleosbrowser/browser"
	"nucleosbrowser/cdp/cdptest"
)

// giveRef puts a ref in a session as if a snapshot had shown it: the handle, what was emitted under
// it, and a page that still says the same about the node.
func giveRef(fake *cdptest.Browser, entry *session, key nodeKey) {
	entry.refs["e1"] = key
	if entry.emitted == nil {
		entry.emitted = map[string]browser.Element{}
	}
	entry.emitted["e1"] = browser.Element{Ref: "e1", Role: "button", Name: "Send"}
	fake.Handle("Accessibility.getFullAXTree", func(cdptest.Call) (any, error) {
		return map[string]any{"nodes": []any{map[string]any{
			"nodeId": "1", "backendDOMNodeId": key.backend,
			"role": map[string]any{"value": "button"}, "name": map[string]any{"value": "Send"},
		}}}, nil
	})
}

// scriptAim answers the aim question with one payload per call, repeating the last, and every other
// function call with a payload that refuses nothing.
func scriptAim(fake *cdptest.Browser, payloads ...string) {
	asked := 0
	fake.Handle("Runtime.callFunctionOn", func(call cdptest.Call) (any, error) {
		if !strings.Contains(string(call.Params), "elementFromPoint") {
			return reachable(), nil
		}
		payload := payloads[min(asked, len(payloads)-1)]
		asked++
		return map[string]any{"result": map[string]any{"value": payload}}, nil
	})
}

func TestARefusedClickNeverArmsAWrite(t *testing.T) {
	const clear = `{"x":10,"y":10,"sized":true,"reached":true}`
	for name, later := range map[string]string{
		"covered after the move":  `{"x":10,"y":10,"sized":true,"reached":false}`,
		"disabled after the move": `{"x":10,"y":10,"sized":true,"reached":true,"disabled":true}`,
		"gone after the move":     `{"sized":false,"reached":false}`,
	} {
		t.Run(name, func(t *testing.T) {
			fake, driver := connected(t)
			id := withRef(t, fake, driver)
			scriptAim(fake, clear, later)

			result, err := driver.Act(context.Background(), id, browser.Action{Kind: browser.ActionClick, Ref: "e1"})
			if err != nil {
				t.Fatalf("Act: %v", err)
			}
			if result.Refusal == nil || result.Performed != browser.PerformedNo {
				t.Fatalf("result = %+v, want a refusal with nothing performed", result)
			}
			for _, call := range fake.Calls() {
				if call.Method == "DOM.describeNode" || strings.Contains(string(call.Params), "this.form") {
					t.Errorf("a refused click asked about the form, so it armed the write window: %s", call.Method)
				}
			}
		})
	}
}

func TestAMovedTargetIsAimedAgainAndThenGivenUpOn(t *testing.T) {
	at := func(y string) string { return `{"x":10,"y":` + y + `,"sized":true,"reached":true}` }
	for name, one := range map[string]struct {
		payloads []string
		pressed  bool
	}{
		"settles":      {[]string{at("10"), at("60"), at("60")}, true},
		"never stands": {[]string{at("10"), at("60"), at("10"), at("60"), at("10"), at("60")}, false},
	} {
		t.Run(name, func(t *testing.T) {
			fake, driver := connected(t)
			id := withRef(t, fake, driver)
			scriptAim(fake, one.payloads...)

			result, err := driver.Act(context.Background(), id, browser.Action{Kind: browser.ActionClick, Ref: "e1"})
			if err != nil {
				t.Fatalf("Act: %v", err)
			}
			pressed := false
			for _, event := range mouseEvents(fake) {
				if event["type"] == "mousePressed" {
					pressed = true
				}
			}
			if pressed != one.pressed || (result.Refusal == nil) != one.pressed {
				t.Fatalf("pressed = %v, refusal = %+v", pressed, result.Refusal)
			}
		})
	}
}
