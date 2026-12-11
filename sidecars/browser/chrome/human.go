// §spec pilar-de-browser

package chrome

import (
	"context"
	"encoding/json"
	"fmt"
	"sync"
	"time"

	"nucleosbrowser/browser"
	"nucleosbrowser/cdp"
)

// Human drives the browser a person is looking at, which mostly means not driving it.
//
// It is a different type, not a flag on Driver: holding a Driver means the fence is attached
// (Connect arms the interception, refuses if it cannot, no other way to build one). A headful
// browser has no fence, since the person is acting and a fence would stop the login the handover
// exists for. A boolean would make the Driver type promise nothing.
//
// It records: the hosts a person crosses DURING a login are the candidates that may be granted as a
// set when the wheel comes back, and nothing else can see them. That is the reason a headful
// browser is attached over CDP at all.
//
// It refuses the agent's verbs: Snapshot, Act and Screenshot fail with browser.ErrPersonIsDriving.
// The núcleo already refuses them from its own record; this is the second layer, and for Screenshot
// the one that matters most (a login form with a password half-typed).
type Human struct {
	conn *cdp.Conn

	mu     sync.Mutex
	id     browser.SessionID
	target string
	cdp    cdp.SessionID
	// rec is the chain. Its own lock: onEvent records from the connection's goroutine.
	rec chainRecorder

	unsubscribe func()

	// tabs waits for the browser's own window and checks a new tab came alive. See tabWatch.
	tabs *tabWatch
}

// ConnectHuman attaches to a headful browser and starts recording where the person goes.
//
// Discovery is at the BROWSER level and covers every target, popups included: an SSO login is very
// often a popup, and a chain recorded only from the first tab would miss the identity provider.
func ConnectHuman(ctx context.Context, conn *cdp.Conn) (*Human, error) {
	human := &Human{conn: conn, tabs: newTabWatch()}
	human.unsubscribe = conn.OnEvent(human.onEvent)
	if _, err := conn.Call(ctx, cdp.BrowserSession, "Target.setDiscoverTargets", map[string]any{
		"discover": true,
	}); err != nil {
		human.unsubscribe()
		return nil, fmt.Errorf("chrome: cannot watch where the person goes: %w", err)
	}
	return human, nil
}

func (h *Human) Name() string { return "chrome-human" }

// onEvent records every url a page target reports.
//
// targetInfoChanged fires on each navigation, so the chain is the order the person moved in.
// Filtering to https happens later, in browser_policy's granted_origins, so this stays a faithful
// record and the grant rules live in one place.
func (h *Human) onEvent(event cdp.Event) {
	switch event.Method {
	case "Target.targetCreated", "Target.targetInfoChanged":
	default:
		return
	}
	var params struct {
		TargetInfo struct {
			TargetID string `json:"targetId"`
			Type     string `json:"type"`
			URL      string `json:"url"`
		} `json:"targetInfo"`
	}
	if err := json.Unmarshal(event.Params, &params); err != nil {
		return
	}
	if event.Method == "Target.targetInfoChanged" && params.TargetInfo.Type == "page" {
		h.tabs.observe(event)
	}
	if params.TargetInfo.Type != "page" || params.TargetInfo.URL == "" {
		return
	}
	h.record(params.TargetInfo.URL)
}

// record appends a url unless it is the one already at the end. See chainRecorder.
func (h *Human) record(url string) { h.rec.record(url) }

// Chain is what the person's navigation produced, in order.
func (h *Human) Chain() []string { return h.rec.Chain() }

// Open shows the person the page, in a real window.
//
// Unlike the agent's Open there is no pause-arm-navigate dance: the target is created at the
// destination directly.
//
// It waits for the browser's own window first: over the DevTools pipe the browser answers its first
// command long before it has built its startup window, and a tab created in the gap shows up as a
// target and never loads. So the tab is created only once the browser's own first page has
// reported its state, and a tab that then reports nothing is made again. See tabWatch.
func (h *Human) Open(ctx context.Context, req browser.OpenRequest) (browser.Session, error) {
	targetID, err := h.tabs.makeLive(ctx, func(ctx context.Context) (string, error) {
		created, err := h.conn.Call(ctx, cdp.BrowserSession, "Target.createTarget", map[string]any{
			"url": req.URL,
		})
		if err != nil {
			return "", fmt.Errorf("opening the person's window: %w", err)
		}
		var target struct {
			TargetID string `json:"targetId"`
		}
		if err := json.Unmarshal(created, &target); err != nil {
			return "", err
		}
		return target.TargetID, nil
	}, func(ctx context.Context, id string) {
		_, _ = h.conn.Call(ctx, cdp.BrowserSession, "Target.closeTarget", map[string]any{"targetId": id})
	})
	if err != nil {
		return browser.Session{}, err
	}

	attached, err := h.conn.Call(ctx, cdp.BrowserSession, "Target.attachToTarget", map[string]any{
		"targetId": targetID,
		"flatten":  true,
	})
	if err != nil {
		return browser.Session{}, fmt.Errorf("attaching to the person's window: %w", err)
	}
	var session struct {
		SessionID cdp.SessionID `json:"sessionId"`
	}
	if err := json.Unmarshal(attached, &session); err != nil {
		return browser.Session{}, err
	}

	h.mu.Lock()
	h.id = browser.SessionID("h1")
	h.target = targetID
	h.cdp = session.SessionID
	id := h.id
	h.mu.Unlock()

	// The requested url is recorded even if the target never reports it (the window may close
	// before it loads); a chain missing its own destination would grant the identity provider alone.
	h.record(req.URL)

	return browser.Session{
		ID:           id,
		Mode:         browser.ModeHuman,
		RequestedURL: req.URL,
		FinalURL:     req.URL,
	}, nil
}

// Close ends the person's window.
func (h *Human) Close(ctx context.Context, id browser.SessionID) error {
	h.mu.Lock()
	if h.id != id || h.target == "" {
		h.mu.Unlock()
		return browser.ErrNoSuchSession
	}
	target := h.target
	h.target = ""
	// The recorder stops here rather than on the connection closing: tabs Chrome touches while
	// shutting down are not somewhere anyone chose to go, but would reach `grant` looking like it.
	h.mu.Unlock()
	h.rec.stop()

	closing, cancel := context.WithTimeout(context.WithoutCancel(ctx), 10*time.Second)
	defer cancel()
	_, err := h.conn.Call(closing, cdp.BrowserSession, "Target.closeTarget", map[string]any{
		"targetId": target,
	})
	return err
}

// Snapshot is refused: the page in front of the person is theirs.
func (h *Human) Snapshot(context.Context, browser.SessionID, browser.SnapshotRequest) (browser.Snapshot, error) {
	return browser.Snapshot{}, browser.ErrPersonIsDriving
}

// Act is refused, at the last possible layer.
func (h *Human) Act(context.Context, browser.SessionID, browser.Action) (browser.ActResult, error) {
	return browser.ActResult{}, browser.ErrPersonIsDriving
}

// Screenshot is refused, the sharpest refusal: the wheel is almost always handed over for a login,
// so the pixels are a password field.
func (h *Human) Screenshot(context.Context, browser.SessionID) ([]byte, error) {
	return nil, browser.ErrPersonIsDriving
}

// Look is refused for the same reason as Screenshot: it is the picture an AGENT would receive, here
// a password field with labels attached.
func (h *Human) Look(context.Context, browser.SessionID) (browser.LookResult, error) {
	return browser.LookResult{}, browser.ErrPersonIsDriving
}

// Handoff is refused: the person already has it.
func (h *Human) Handoff(context.Context, browser.SessionID, string) (browser.HandoffTicket, error) {
	return browser.HandoffTicket{}, browser.ErrPersonIsDriving
}

// Detach stops the recorder. Called when the browser behind it is going away.
func (h *Human) Detach() {
	h.rec.stop()
	h.mu.Lock()
	unsubscribe := h.unsubscribe
	h.unsubscribe = nil
	h.mu.Unlock()
	if unsubscribe != nil {
		unsubscribe()
	}
}
