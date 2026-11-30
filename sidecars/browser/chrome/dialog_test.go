// §spec pilar-de-browser

package chrome

import (
	"encoding/json"
	"testing"
	"time"

	"nucleosbrowser/cdp/cdptest"
)

// dialogAnswers waits for the driver to answer a dialog and hands back what it said.
//
// Polled, because the driver handles the event on its own dispatch goroutine; reading the calls
// straight after Emit is a race.
func dialogAnswers(t *testing.T, fake *cdptest.Browser, want int) []map[string]any {
	t.Helper()
	deadline := time.Now().Add(3 * time.Second)
	for {
		var answers []map[string]any
		for _, call := range fake.Calls() {
			if call.Method != "Page.handleJavaScriptDialog" {
				continue
			}
			var params map[string]any
			if err := json.Unmarshal(call.Params, &params); err != nil {
				t.Fatalf("the answer was unreadable: %v", err)
			}
			answers = append(answers, params)
		}
		if len(answers) >= want {
			return answers
		}
		if !time.Now().Before(deadline) {
			t.Fatalf("the page was answered %d time(s) and asked %d; a question left unanswered freezes"+
				" the renderer for the life of the session", len(answers), want)
		}
		time.Sleep(5 * time.Millisecond)
	}
}

// TestAQuestionThePageAsksIsAnsweredAndTheAnswerIsNo. First, the page IS answered: dialogs block the
// renderer until the attached CDP client (us) answers. Second, the answer is no (§6.0: the question
// is on a surface the adversary controls, and accepting decides on somebody's behalf), except
// beforeunload, which fires after the agent said goto or back and must not silently cancel it.
func TestAQuestionThePageAsksIsAnsweredAndTheAnswerIsNo(t *testing.T) {
	for _, one := range []struct {
		kind   string
		accept bool
		answer string
	}{
		{kind: "confirm", accept: false, answer: "dismissed"},
		{kind: "alert", accept: false, answer: "dismissed"},
		{kind: "prompt", accept: false, answer: "dismissed"},
		{kind: "beforeunload", accept: true, answer: "accepted"},
	} {
		t.Run(one.kind, func(t *testing.T) {
			fake, driver := connected(t)
			id := withRef(t, fake, driver)

			fake.Emit("S1", "Page.javascriptDialogOpening", map[string]any{
				"type":    one.kind,
				"message": "Delete everything?",
				"url":     "https://example.org/settings",
			})

			answers := dialogAnswers(t, fake, 1)
			if answers[0]["accept"] != one.accept {
				t.Errorf("a %s was answered accept=%v, want %v", one.kind, answers[0]["accept"], one.accept)
			}

			// And the agent is told: a silently declined confirmation reads as a broken button.
			snapshot := snapshotOf(t, driver, id)
			if len(snapshot.Dialogs) != 1 {
				t.Fatalf("the reading carried %d dialogs; the agent has no other way to learn one happened", len(snapshot.Dialogs))
			}
			asked := snapshot.Dialogs[0]
			if asked.Kind != one.kind || asked.Answer != one.answer {
				t.Errorf("the reading said %+v, want kind %q answered %q", asked, one.kind, one.answer)
			}
			if asked.Message != "Delete everything?" {
				t.Errorf("the question itself was lost: %q. What was asked is the half the agent"+
					" needs to decide whether no was the wrong answer", asked.Message)
			}
		})
	}
}

// TestAPageThatAsksForeverDoesNotFillTheReading. Every question is still answered (an unanswered
// one is a frozen renderer); only the number the READING carries is bounded.
func TestAPageThatAsksForeverDoesNotFillTheReading(t *testing.T) {
	fake, driver := connected(t)
	id := withRef(t, fake, driver)

	const asked = dialogsRemembered + 4
	for i := 0; i < asked; i++ {
		fake.Emit("S1", "Page.javascriptDialogOpening", map[string]any{
			"type": "alert", "message": "again", "url": "https://example.org/",
		})
	}

	if answers := dialogAnswers(t, fake, asked); len(answers) != asked {
		t.Errorf("%d of %d questions were answered; the unanswered ones are frozen renderers", len(answers), asked)
	}
	if got := len(snapshotOf(t, driver, id).Dialogs); got != dialogsRemembered {
		t.Errorf("the reading carried %d dialogs, want the cap of %d", got, dialogsRemembered)
	}
}
