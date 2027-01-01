package chrome

import (
	"testing"

	"nucleosbrowser/browser"
)

func TestABlobDownloadIsReportedOnTheAct(t *testing.T) {
	fake, driver, id := attributed(t)
	onGesture(fake, "Input.dispatchMouseEvent", func() {
		fake.Emit("", "Browser.downloadWillBegin", map[string]any{
			"frameId": "F1", "url": "blob:https://example.org/abc",
		})
	})

	result := act(t, driver, id, click)
	if result.Outcome != browser.OutcomeRefused || result.Refusal.Consequence != browser.ConsequenceDownload {
		t.Fatalf("a refused download was not reported: %+v %+v", result, result.Refusal)
	}
	if result.Refusal.Next != browser.NextHandoff {
		t.Errorf("next = %q, want handoff", result.Refusal.Next)
	}
}
