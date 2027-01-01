//go:build browsergate

// §spec pilar-de-browser

package gate_test

import (
	"context"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"testing"

	"nucleosbrowser/browser"
)

// Criterion 24: a refused open closes its session and holds nothing, so the next open works.
func TestARefusedOpenHoldsNoSlot(t *testing.T) {
	s := newSite(t)
	driver, _ := fenced(t, admitting(s))
	ctx := context.Background()

	for i := range 3 {
		session, err := driver.Open(ctx, browser.OpenRequest{URL: "file:///etc/hosts"})
		if err != nil {
			t.Fatalf("open %d: %v", i, err)
		}
		if session.Refusal == nil || !session.Closed {
			t.Fatalf("open %d was not refused and closed: %+v", i, session)
		}
		if err := driver.Close(ctx, session.ID); !errors.Is(err, browser.ErrNoSuchSession) {
			t.Fatalf("open %d left a session behind: %v", i, err)
		}
	}
	session, err := driver.Open(ctx, browser.OpenRequest{URL: s.origin()})
	if err != nil {
		t.Fatalf("fourth open: %v", err)
	}
	if session.Refusal != nil || session.Closed {
		t.Fatalf("fourth open was refused: %+v", session)
	}
}

// Criterion 25: a blocked iframe and a blocked window.open on load do not refuse the open.
func TestAPageWithBlockedFrameAndPopupStaysOpen(t *testing.T) {
	elsewhere := httptest.NewServer(http.NotFoundHandler())
	t.Cleanup(elsewhere.Close)
	page := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.Header().Set("Content-Type", "text/html")
		fmt.Fprintf(w, `<!doctype html><h1>here</h1><iframe src=%q></iframe><script>window.open(%q)</script>`,
			elsewhere.URL+"/frame", elsewhere.URL+"/popup")
	}))
	t.Cleanup(page.Close)

	s := newSite(t)
	policy := admitting(s)
	policy.Loopback = []string{page.URL}
	driver, _ := fenced(t, policy)

	session, err := driver.Open(context.Background(), browser.OpenRequest{URL: page.URL})
	if err != nil {
		t.Fatalf("open: %v", err)
	}
	if session.Refusal != nil || session.Closed {
		t.Fatalf("the open was refused by something that is not the page: %+v", session)
	}
	// Open, and usable: the session it gave reads the page.
	snapshot, err := driver.Snapshot(context.Background(), session.ID, browser.SnapshotRequest{})
	if err != nil {
		t.Fatalf("the open session cannot be read: %v", err)
	}
	if !says(snapshot, "here") {
		t.Errorf("the open session does not show the page: %+v", snapshot.Elements)
	}
}
