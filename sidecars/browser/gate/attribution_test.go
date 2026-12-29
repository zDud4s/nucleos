//go:build browsergate

package gate_test

import (
	"context"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"nucleosbrowser/browser"
	"nucleosbrowser/chrome"
)

// What the fence stopped, told to the agent on the act that caused it, against a real browser.

// pagesSite serves the given markup by path, and records what arrives like every other gate site.
func pagesSite(t *testing.T, pages map[string]string) *site {
	t.Helper()
	s := &site{arrived: make(chan string, 128)}
	s.Server = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		s.note(r)
		body, ok := pages[r.URL.Path]
		if !ok {
			http.NotFound(w, r)
			return
		}
		w.Header().Set("Content-Type", "text/html; charset=utf-8")
		fmt.Fprint(w, strings.ReplaceAll(body, "{other}", "http://localhost:"+portOf(r.Host)))
	}))
	t.Cleanup(s.Close)
	return s
}

// clickOn opens path and clicks the element of that name.
func clickOn(t *testing.T, ctx context.Context, driver *chrome.Driver, url, name string) (browser.SessionID, browser.ActResult) {
	t.Helper()
	session, err := driver.Open(ctx, browser.OpenRequest{URL: url})
	if err != nil {
		t.Fatalf("open: %v", err)
	}
	snapshot, err := driver.Snapshot(ctx, session.ID, browser.SnapshotRequest{})
	if err != nil {
		t.Fatalf("snapshot: %v", err)
	}
	ref := findRef(t, snapshot, name)
	result, err := driver.Act(ctx, session.ID, browser.Action{Kind: browser.ActionClick, Ref: ref})
	if err != nil {
		t.Fatalf("act: %v", err)
	}
	return session.ID, result
}

func TestAClickWhoseFetchIsStoppedSaysSoOnTheAct(t *testing.T) {
	site := pagesSite(t, map[string]string{
		"/save": `<!doctype html><title>save</title>
			<button onclick="fetch('/api', {method: 'POST', body: 'x'}).catch(() => {})">Save</button>`,
	})
	driver, _ := fenced(t, admitting(site))
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()

	id, result := clickOn(t, ctx, driver, site.origin()+"/save", "Save")
	if result.Outcome != browser.OutcomeDone {
		t.Fatalf("a script's request refused the click: %+v", result.Refusal)
	}
	listed := false
	for _, stopped := range result.Stopped {
		if stopped.Consequence == browser.ConsequencePageRequest && stopped.Attribution == "during" {
			listed = true
		}
	}
	if !listed {
		t.Errorf("the act does not say the request was stopped: %+v", result.Stopped)
	}
	after, err := driver.Snapshot(ctx, id, browser.SnapshotRequest{})
	if err != nil {
		t.Fatalf("snapshot after: %v", err)
	}
	if after.Blocked == nil || after.Blocked.Consequence != browser.ConsequencePageRequest {
		t.Errorf("the snapshot does not count the stopped request: %+v", after.Blocked)
	}
	if site.reached("POST /api", settle) {
		t.Error("the POST left the machine")
	}
}

func TestAStoppedSubmissionRefusesTheClick(t *testing.T) {
	const form = `<!doctype html><title>form</title>
		<form method=post action="/submit"><button type=submit>Send</button></form>`
	pages := map[string]string{
		"/form":   form,
		"/framed": `<!doctype html><title>framed</title><iframe src="{other}/form"></iframe>`,
		// Stopped by the injected form-action alone: a mailto: submission never becomes a request.
		"/mail": `<!doctype html><title>mail</title>
			<form action="mailto:someone@nucleos.invalid"><button type=submit>Send</button></form>`,
	}
	for _, path := range []string{"/form", "/framed", "/mail"} {
		t.Run(strings.TrimPrefix(path, "/"), func(t *testing.T) {
			site := pagesSite(t, pages)
			policy := admitting(site)
			policy.Loopback = append(policy.Loopback, strings.Replace(site.origin(), "127.0.0.1", "localhost", 1))
			driver, _ := fenced(t, policy)
			ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
			defer cancel()

			_, result := clickOn(t, ctx, driver, site.origin()+path, "Send")
			if result.Outcome != browser.OutcomeRefused {
				t.Fatalf("the submission was stopped and the click did not say so: %+v", result)
			}
			if result.Refusal.Consequence != browser.ConsequenceForm || result.Performed != browser.PerformedYes {
				t.Errorf("consequence %q performed %q, want form-submission and yes",
					result.Refusal.Consequence, result.Performed)
			}
			if site.reached("POST /submit", settle) {
				t.Error("the POST left the machine")
			}
		})
	}
}

func TestABlockedFrameDoesNotRefuseTheAct(t *testing.T) {
	site := pagesSite(t, map[string]string{
		"/start":   `<!doctype html><title>start</title><p>start</p>`,
		"/framing": `<!doctype html><title>framing</title><p>own words</p><iframe src="https://elsewhere.invalid/ad"></iframe>`,
	})
	driver, _ := fenced(t, admitting(site))
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()

	session, err := driver.Open(ctx, browser.OpenRequest{URL: site.origin() + "/start"})
	if err != nil {
		t.Fatalf("open: %v", err)
	}
	result, err := driver.Act(ctx, session.ID, browser.Action{Kind: browser.ActionGoto, Text: site.origin() + "/framing"})
	if err != nil {
		t.Fatalf("goto: %v", err)
	}
	if result.Outcome != browser.OutcomeDone {
		t.Fatalf("a blocked frame refused the navigation: %+v", result.Refusal)
	}
	after, err := driver.Snapshot(ctx, session.ID, browser.SnapshotRequest{})
	if err != nil {
		t.Fatalf("snapshot after: %v", err)
	}
	if after.Blocked == nil || after.Blocked.Count < 1 {
		t.Errorf("the blocked frame is not counted: %+v", after.Blocked)
	}
}

func TestABlankTargetLinkSaysToGoThere(t *testing.T) {
	site := pagesSite(t, map[string]string{
		"/links": `<!doctype html><title>links</title><a href="/next" target="_blank">Report</a>`,
		"/next":  `<!doctype html><title>next</title><p>next</p>`,
	})
	driver, _ := fenced(t, admitting(site))
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()

	_, result := clickOn(t, ctx, driver, site.origin()+"/links", "Report")
	if result.Outcome != browser.OutcomeRefused {
		t.Fatalf("the new window was closed and the click did not say so: %+v", result)
	}
	if result.Refusal.Consequence != browser.ConsequenceNewTarget || result.Refusal.Next != browser.NextGoto {
		t.Errorf("consequence %q next %q, want new-target and goto", result.Refusal.Consequence, result.Refusal.Next)
	}
	if strings.Contains(result.Refusal.Detail, "/next") || strings.Contains(result.Refusal.Detail, "http") {
		t.Errorf("the detail carries a URL: %q", result.Refusal.Detail)
	}
}
