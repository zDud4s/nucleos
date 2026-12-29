// §spec browser-accoes-fiaveis
package chrome

import (
	"encoding/json"
	"strings"
	"testing"

	"nucleosbrowser/browser"
	"nucleosbrowser/cdp/cdptest"
)

// typingPage answers the typing questions as told, and everything else as a page that is fine.
func typingPage(fake *cdptest.Browser, ready, held string) {
	fake.Handle("Runtime.callFunctionOn", func(call cdptest.Call) (any, error) {
		var params struct {
			Function string `json:"functionDeclaration"`
		}
		if err := json.Unmarshal(call.Params, &params); err != nil {
			return nil, err
		}
		switch params.Function {
		case prepareTypingScript:
			return aimAnswer(ready), nil
		case heldScript:
			return aimAnswer(held), nil
		}
		return reachable(), nil
	})
}

// TestTypeWithoutFocusWritesNothing. Text goes wherever focus is, so a field that did not take it
// gets nothing written at all, and neither does any other.
func TestTypeWithoutFocusWritesNothing(t *testing.T) {
	for _, ready := range []string{"no-focus", "not-editable", "read-only"} {
		for _, text := range []string{"ada", ""} {
			fake, driver := connected(t)
			id := withRef(t, fake, driver)
			typingPage(fake, ready, "match")

			result := act(t, driver, id, browser.Action{Kind: browser.ActionType, Ref: "e1", Text: text})

			if result.Outcome != browser.OutcomeRefused || result.Refusal.Consequence != browser.ConsequenceNotApplicable {
				t.Fatalf("%s: %+v", ready, result)
			}
			if result.Performed != browser.PerformedNo || result.FieldMatches != nil {
				t.Errorf("%s: performed %q, field_matches %v", ready, result.Performed, result.FieldMatches)
			}
			if n := keysSent(fake); n != 0 {
				t.Errorf("%s: %d input events were sent", ready, n)
			}
		}
	}
}

// TestTypeSaysWhetherTheFieldHoldsIt. A field that changed the text is done, not refused, and the
// text is in nothing that comes back.
func TestTypeSaysWhetherTheFieldHoldsIt(t *testing.T) {
	const secret = "hunter2-secret"
	for held, want := range map[string]bool{"match": true, "differ": false} {
		fake, driver := connected(t)
		id := withRef(t, fake, driver)
		typingPage(fake, "ready", held)

		result := act(t, driver, id, browser.Action{Kind: browser.ActionType, Ref: "e1", Text: secret})

		if result.Outcome != browser.OutcomeDone || result.FieldMatches == nil || *result.FieldMatches != want {
			t.Fatalf("%s: %+v", held, result)
		}
		encoded, err := json.Marshal(result)
		if err != nil {
			t.Fatal(err)
		}
		if strings.Contains(string(encoded), secret) {
			t.Errorf("the typed text came back: %s", encoded)
		}
	}
}

// TestTypingNothingDeletesTheSelection. An empty insert would leave the old text where it was.
func TestTypingNothingDeletesTheSelection(t *testing.T) {
	fake, driver := connected(t)
	id := withRef(t, fake, driver)

	result := act(t, driver, id, browser.Action{Kind: browser.ActionType, Ref: "e1"})

	if result.Outcome != browser.OutcomeDone || result.Performed != browser.PerformedYes {
		t.Fatalf("%+v", result)
	}
	if down := paramsOf(t, fake, "Input.dispatchKeyEvent", 0); down["key"] != "Delete" {
		t.Errorf("the first key was %v", down["key"])
	}
	if n := countCalls(fake, "Input.insertText"); n != 0 {
		t.Errorf("%d inserts", n)
	}
}
