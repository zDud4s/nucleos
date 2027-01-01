//go:build browsergate

package gate_test

import (
	"context"
	"testing"
	"time"

	"nucleosbrowser/browser"
)

func TestASameProcessFrameSubmissionRefusesTheClick(t *testing.T) {
	site := pagesSite(t, map[string]string{
		"/outer": `<!doctype html><title>outer</title><iframe src="/form"></iframe>`,
		"/form": `<!doctype html><title>form</title>
			<form method=post action="/submit"><button type=submit>Send</button></form>`,
	})
	driver, _ := fenced(t, admitting(site))
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()

	_, result := clickOn(t, ctx, driver, site.origin()+"/outer", "Send")
	if result.Outcome != browser.OutcomeRefused || result.Refusal.Consequence != browser.ConsequenceForm {
		t.Fatalf("the frame's submission was not reported on the click: %+v %+v", result, result.Refusal)
	}
	if site.reached("POST /submit", settle) {
		t.Error("the POST left the machine")
	}
}
