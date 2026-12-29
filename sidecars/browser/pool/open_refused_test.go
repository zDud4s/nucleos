package pool

import (
	"context"
	"errors"
	"testing"

	"nucleosbrowser/browser"
)

// Criterion 24a: a refused open registers nothing, so closing its id touches no other session.
func TestClosingARefusedOpenTouchesNoSession(t *testing.T) {
	launcher := &fakeLauncher{}
	pool, _ := testPool(t, launcher, 2)
	ctx := context.Background()
	kept := mustOpen(t, pool, project("one", "https://example.org"))
	launcher.launched()[0].OpenRefusal = &browser.Refusal{Consequence: browser.ConsequenceScheme}
	refused := mustOpen(t, pool, project("one", "https://example.org"))
	if !refused.Closed || refused.ID == kept.ID {
		t.Fatalf("refused = %+v, kept = %s", refused, kept.ID)
	}
	if err := pool.Close(ctx, refused.ID); !errors.Is(err, browser.ErrNoSuchSession) {
		t.Fatalf("closing a refused open: %v", err)
	}
	if err := pool.Close(ctx, kept.ID); err != nil {
		t.Fatalf("closing the kept session: %v", err)
	}
}
