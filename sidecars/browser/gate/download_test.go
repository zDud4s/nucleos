//go:build browsergate

package gate_test

import (
	"context"
	"testing"
	"time"

	"nucleosbrowser/browser"
)

func TestABlobDownloadIsReported(t *testing.T) {
	site := pagesSite(t, map[string]string{
		"/export": `<!doctype html><title>export</title><a id=link download="x.txt">Export</a>
			<script>link.href = URL.createObjectURL(new Blob(['x']));</script>`,
	})
	driver, _ := fenced(t, admitting(site))
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()

	_, result := clickOn(t, ctx, driver, site.origin()+"/export", "Export")
	if result.Outcome != browser.OutcomeRefused {
		t.Fatalf("the download was denied and the click did not say so: %+v", result)
	}
	if result.Refusal.Consequence != browser.ConsequenceDownload || result.Refusal.Next != browser.NextHandoff {
		t.Errorf("consequence %q next %q, want download and handoff", result.Refusal.Consequence, result.Refusal.Next)
	}
}
