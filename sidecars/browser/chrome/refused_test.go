package chrome

import (
	"context"
	"errors"
	"testing"

	"nucleosbrowser/browser"
	"nucleosbrowser/cdp/cdptest"
)

// Criterion 27: a refused Adopt lets go of the shell's tab and does not close it.
func TestARefusedAdoptKeepsTheShellsTab(t *testing.T) {
	fake, _, driver := connectEmbedded(t)
	fake.Handle("Page.navigate", func(cdptest.Call) (any, error) {
		return map[string]any{"errorText": "net::ERR_UNKNOWN_URL_SCHEME"}, nil
	})
	session, err := driver.Adopt(context.Background(), "TE1", "ws://example.org/")
	if err != nil {
		t.Fatalf("adopt: %v", err)
	}
	if session.Refusal == nil || !session.Closed {
		t.Fatalf("session = %+v", session)
	}
	if fake.IndexOf("Target.closeTarget") >= 0 {
		t.Fatal("the shell's tab was closed")
	}
	if fake.IndexOf("Target.detachFromTarget") < 0 {
		t.Fatal("the tab was not detached")
	}
	if err := driver.Close(context.Background(), session.ID); !errors.Is(err, browser.ErrNoSuchSession) {
		t.Fatalf("the session was kept: %v", err)
	}
}

// Criterion 29b: allow on an id another wait's sites released is accepted; nothing else late is.
func TestAnAnswerAfterReleaseSucceeds(t *testing.T) {
	ctx := context.Background()
	fake, driver, id := attachedOwner(t)
	pause(fake, "r1", "https://elsewhere.test/", "F1", "Document")
	held := nextNavigation(t, driver, id)
	if err := driver.AuthorizeOwnerSites(ctx, id, []string{"elsewhere.test"}); err != nil {
		t.Fatal(err)
	}
	if err := driver.AnswerOwnerNavigation(ctx, id, held.ID, false); !errors.Is(err, browser.ErrNoSuchNavigation) {
		t.Fatalf("deny after release: %v", err)
	}
	if err := driver.AnswerOwnerNavigation(ctx, id, held.ID, true); err != nil {
		t.Fatalf("allow after release: %v", err)
	}
	pause(fake, "r2", "https://third.test/", "F1", "Document")
	denied := nextNavigation(t, driver, id)
	if err := driver.AnswerOwnerNavigation(ctx, id, denied.ID, false); err != nil {
		t.Fatal(err)
	}
	if err := driver.AnswerOwnerNavigation(ctx, id, denied.ID, true); !errors.Is(err, browser.ErrNoSuchNavigation) {
		t.Fatalf("allow after deny: %v", err)
	}
}
