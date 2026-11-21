// §spec agente-nas-abas-do-dono

package pool

import (
	"context"
	"errors"
	"slices"
	"testing"
	"time"

	"nucleosbrowser/browser"
	"nucleosbrowser/cdp/cdptest"
)

// ownerView is a webview whose tab T1 is a page on https://app.example.org.
func ownerView(t *testing.T) *webview {
	t.Helper()
	view := newWebview(t)
	view.addPage("T1", "n1")
	view.cdp.Handle("Target.getTargetInfo", func(cdptest.Call) (any, error) {
		return map[string]any{"targetInfo": map[string]any{
			"targetId": "T1", "type": "page", "url": "https://app.example.org/inbox", "title": "Inbox",
		}}, nil
	})
	view.cdp.Handle("Page.getFrameTree", func(cdptest.Call) (any, error) {
		return map[string]any{"frameTree": map[string]any{"frame": map[string]any{"id": "F1"}}}, nil
	})
	return view
}

func attachOwner(t *testing.T, pool *Pool, view *webview, target string) (browser.OwnerAttachReply, error) {
	t.Helper()
	return pool.AttachOwner(context.Background(), browser.OwnerAttachRequest{CDPHTTP: view.server.URL, TargetID: target})
}

func TestAttachOwnerReturnsAPoolSessionAndTheTabsSite(t *testing.T) {
	pool, _ := testPool(t, &fakeLauncher{}, 4)
	view := ownerView(t)
	reply, err := attachOwner(t, pool, view, "T1")
	if err != nil {
		t.Fatalf("attach: %v", err)
	}
	if reply.Site != "example.org" || reply.Session.ID == "" || reply.Session.FinalURL != "https://app.example.org/inbox" {
		t.Fatalf("reply = %+v", reply)
	}
	if view.cdp.IndexOf("Fetch.enable") < 0 {
		t.Fatalf("navigations are not held: %v", view.cdp.Methods())
	}
}

func TestAttachOwnerValidatesTheTarget(t *testing.T) {
	pool, _ := testPool(t, &fakeLauncher{}, 4)
	view := ownerView(t)
	view.mu.Lock()
	view.targets = append(view.targets, map[string]string{"id": "W1", "type": "service_worker"})
	view.mu.Unlock()

	for _, target := range []string{"ghost", "W1"} {
		if _, err := attachOwner(t, pool, view, target); !errors.Is(err, browser.ErrNoSuchTarget) {
			t.Errorf("target %q: err = %v, want ErrNoSuchTarget", target, err)
		}
	}
	if _, err := attachOwner(t, pool, view, " "); !errors.Is(err, browser.ErrBadAttach) {
		t.Errorf("empty target: err = %v, want ErrBadAttach", err)
	}
	if _, err := pool.AttachOwner(context.Background(), browser.OwnerAttachRequest{CDPHTTP: "http://example.com:9222", TargetID: "T1"}); !errors.Is(err, browser.ErrBadCDPAddress) {
		t.Errorf("remote address: err = %v, want ErrBadCDPAddress", err)
	}
	if slices.Contains(view.cdp.Methods(), "Target.attachToTarget") {
		t.Error("attached to a target that failed validation")
	}
}

func TestAttachOwnerAllowsOneAttachPerTabUntilItIsReleased(t *testing.T) {
	pool, _ := testPool(t, &fakeLauncher{}, 4)
	view := ownerView(t)
	first, err := attachOwner(t, pool, view, "T1")
	if err != nil {
		t.Fatalf("attach: %v", err)
	}
	if _, err := attachOwner(t, pool, view, "T1"); !errors.Is(err, browser.ErrTabBusy) {
		t.Fatalf("second attach err = %v, want ErrTabBusy", err)
	}
	if err := pool.DetachOwner(context.Background(), first.Session.ID); err != nil {
		t.Fatalf("detach: %v", err)
	}
	if slices.Contains(view.cdp.Methods(), "Target.closeTarget") {
		t.Fatal("detaching closed the owner's tab")
	}
	if _, err := attachOwner(t, pool, view, "T1"); err != nil {
		t.Fatalf("re-attach after detach: %v", err)
	}
}

func TestOwnerSessionIsRoutedByItsPoolId(t *testing.T) {
	pool, _ := testPool(t, &fakeLauncher{}, 4)
	view := ownerView(t)
	reply, err := attachOwner(t, pool, view, "T1")
	if err != nil {
		t.Fatalf("attach: %v", err)
	}
	id := reply.Session.ID
	view.cdp.Emit("SE-T1", "Fetch.requestPaused", map[string]any{
		"requestId":    "r1",
		"request":      map[string]any{"url": "https://bank.test/login", "method": "GET"},
		"frameId":      "F1",
		"resourceType": "Document",
	})
	out, err := pool.OwnerNavigations(context.Background(), id, 3*time.Second)
	if err != nil || len(out) != 1 {
		t.Fatalf("navigations = %v, %v", out, err)
	}
	if out[0].SessionID != id || out[0].Site != "bank.test" {
		t.Fatalf("navigation = %+v, want the pool's id %s", out[0], id)
	}
	if err := pool.AnswerOwnerNavigation(context.Background(), id, out[0].ID, false); err != nil {
		t.Fatalf("answer: %v", err)
	}
	if err := pool.AuthorizeOwnerSites(context.Background(), id, []string{"bank.test"}); err != nil {
		t.Fatalf("authorize: %v", err)
	}
	if err := pool.AnswerOwnerNavigation(context.Background(), id, out[0].ID, true); !errors.Is(err, browser.ErrNoSuchNavigation) {
		t.Errorf("answering twice: err = %v, want ErrNoSuchNavigation", err)
	}
}

func TestOwnerVerbsRefuseAForeignSession(t *testing.T) {
	pool, _ := testPool(t, &fakeLauncher{}, 4)
	if _, err := pool.OwnerNavigations(context.Background(), "s99", 0); !errors.Is(err, browser.ErrNoSuchSession) {
		t.Errorf("unknown session: err = %v", err)
	}
	if err := pool.DetachOwner(context.Background(), "s99"); !errors.Is(err, browser.ErrNoSuchSession) {
		t.Errorf("unknown session detach: err = %v", err)
	}
}

func TestOwnerIdleDetachFreesThePoolSlot(t *testing.T) {
	pool, _ := testPool(t, &fakeLauncher{}, 4)
	pool.ownerTune = &ownerTuning{idle: 60 * time.Millisecond, hold: time.Second}
	view := ownerView(t)
	reply, err := attachOwner(t, pool, view, "T1")
	if err != nil {
		t.Fatalf("attach: %v", err)
	}
	deadline := time.Now().Add(3 * time.Second)
	for {
		if _, err := pool.OwnerNavigations(context.Background(), reply.Session.ID, 0); errors.Is(err, browser.ErrNoSuchSession) {
			break
		}
		if time.Now().After(deadline) {
			t.Fatal("the idle session was never released")
		}
		time.Sleep(20 * time.Millisecond)
	}
	// The slot is free again.
	deadline = time.Now().Add(3 * time.Second)
	for {
		_, err := attachOwner(t, pool, view, "T1")
		if err == nil {
			break
		}
		if !errors.Is(err, browser.ErrTabBusy) || time.Now().After(deadline) {
			t.Fatalf("re-attach after idle: %v", err)
		}
		time.Sleep(20 * time.Millisecond)
	}
	if slices.Contains(view.cdp.Methods(), "Target.closeTarget") {
		t.Error("the idle detach closed the owner's tab")
	}
}

func TestShutdownReleasesOwnerTabs(t *testing.T) {
	pool, _ := testPool(t, &fakeLauncher{}, 4)
	view := ownerView(t)
	if _, err := attachOwner(t, pool, view, "T1"); err != nil {
		t.Fatalf("attach: %v", err)
	}
	pool.Shutdown(context.Background())
	if view.cdp.IndexOf("Target.detachFromTarget") < 0 {
		t.Errorf("shutdown did not detach: %v", view.cdp.Methods())
	}
	if slices.Contains(view.cdp.Methods(), "Target.closeTarget") {
		t.Error("shutdown closed the owner's tab")
	}
}
