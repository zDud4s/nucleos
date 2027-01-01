//go:build browsergate

package gate_test

import (
	"context"
	"encoding/json"
	"strings"
	"testing"
	"time"

	"nucleosbrowser/browser"
	"nucleosbrowser/cdp"
	"nucleosbrowser/chrome"
	"nucleosbrowser/fence"
	"nucleosbrowser/launch"
)

// New windows, measured against the real browser: whether a page's window is closed before it asks
// the server for anything, and whether the act that asked for it still answers.

// watchedBrowser is fenced plus the connection, so a test can ask the browser which pages it has.
func watchedBrowser(t *testing.T, policy fence.Policy) (*chrome.Driver, *cdp.Conn) {
	t.Helper()
	proxy, err := fence.NewProxy(policy)
	if err != nil {
		t.Fatalf("proxy: %v", err)
	}
	t.Cleanup(func() { _ = proxy.Close() })

	process, err := launch.Start(context.Background(), launch.Options{
		ExecutablePath: chromium(t),
		ProfileDir:     t.TempDir(),
		Mode:           browser.ModeAgent,
		ProxyAddr:      proxy.Addr(),
	}, 45*time.Second)
	if err != nil {
		t.Fatalf("launching chromium: %v", err)
	}
	t.Cleanup(process.Stop)

	conn := cdp.NewPipe(process.Pipe())
	t.Cleanup(func() { _ = conn.Close() })
	ctx, cancel := context.WithTimeout(context.Background(), 45*time.Second)
	defer cancel()
	driver, err := chrome.Connect(ctx, conn, policy)
	if err != nil {
		t.Fatalf("attaching the fence: %v", err)
	}
	return driver, conn
}

// pageTargets is the ids of every page the browser has.
func pageTargets(t *testing.T, ctx context.Context, conn *cdp.Conn) map[string]bool {
	t.Helper()
	raw, err := conn.Call(ctx, cdp.BrowserSession, "Target.getTargets", nil)
	if err != nil {
		t.Fatalf("targets: %v", err)
	}
	var targets struct {
		TargetInfos []struct {
			TargetID string `json:"targetId"`
			Type     string `json:"type"`
		} `json:"targetInfos"`
	}
	if err := json.Unmarshal(raw, &targets); err != nil {
		t.Fatalf("targets: %v", err)
	}
	pages := map[string]bool{}
	for _, target := range targets.TargetInfos {
		if target.Type == "page" {
			pages[target.TargetID] = true
		}
	}
	return pages
}

// samePages waits for the browser to hold exactly the pages it held before.
func samePages(t *testing.T, ctx context.Context, conn *cdp.Conn, before map[string]bool) {
	t.Helper()
	deadline := time.Now().Add(10 * time.Second)
	for {
		now := pageTargets(t, ctx, conn)
		same := len(now) == len(before)
		for id := range now {
			same = same && before[id]
		}
		if same {
			return
		}
		if time.Now().After(deadline) {
			t.Errorf("pages %v, want %v", now, before)
			return
		}
		time.Sleep(200 * time.Millisecond)
	}
}

// stoppedWindow wants an act whose window was stopped: refused, and performed.
func stoppedWindow(t *testing.T, result browser.ActResult) {
	t.Helper()
	if result.Outcome != browser.OutcomeRefused {
		t.Fatalf("the window was stopped and the act did not say so: %+v", result)
	}
	switch result.Refusal.Consequence {
	case browser.ConsequenceNewTarget, browser.ConsequenceActTimeout:
	default:
		t.Errorf("consequence %q, want new-target or act-timeout: %s",
			result.Refusal.Consequence, result.Refusal.Detail)
	}
	if result.Performed == browser.PerformedNo {
		t.Errorf("performed %q for a gesture that reached the page", result.Performed)
	}
}

// TestWindowOpenDoesNotHangTheAct: a button that calls window.open, three times over. Closing the
// window while it is paused can leave the gesture unanswered, and the act still has to answer, well
// inside the caller's patience, and leave a session that works.
func TestWindowOpenDoesNotHangTheAct(t *testing.T) {
	site := pagesSite(t, map[string]string{
		"/start": `<!doctype html><title>start</title>
			<button onclick="window.open('/opened')">Open</button>`,
		"/opened": `<!doctype html><title>opened</title>`,
	})
	driver, conn := watchedBrowser(t, admitting(site))
	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Minute)
	defer cancel()

	session, err := driver.Open(ctx, browser.OpenRequest{URL: site.origin() + "/start"})
	if err != nil {
		t.Fatalf("open: %v", err)
	}
	before := pageTargets(t, ctx, conn)

	for attempt := 1; attempt <= 3; attempt++ {
		snapshot, err := driver.Snapshot(ctx, session.ID, browser.SnapshotRequest{})
		if err != nil {
			t.Fatalf("attempt %d: snapshot: %v", attempt, err)
		}
		ref := refFor(t, snapshot, "Open")

		asked := time.Now()
		result, err := driver.Act(ctx, session.ID, browser.Action{Kind: browser.ActionClick, Ref: ref})
		if err != nil {
			t.Fatalf("attempt %d: act: %v", attempt, err)
		}
		took := time.Since(asked)
		// Per attempt, because which act is slow and what it answered is what tells the causes apart.
		refusal := ""
		if result.Refusal != nil {
			refusal = string(result.Refusal.Consequence) + ": " + result.Refusal.Detail
		}
		t.Logf("attempt %d: took %s, performed %q, %s", attempt, took, result.Performed, refusal)
		if took >= 35*time.Second {
			t.Errorf("attempt %d: the act took %s", attempt, took)
		}
		stoppedWindow(t, result)
		samePages(t, ctx, conn, before)
	}
	if site.reached("GET /opened", settle) {
		t.Error("the new window reached the server")
	}
	if err := driver.Close(ctx, session.ID); err != nil {
		t.Errorf("close: %v", err)
	}
}

// TestEveryUnmadePageIsClosed: no window a page makes survives or reaches the server, however it
// asks for it, and the pages the browser and the driver made themselves are left alone.
func TestEveryUnmadePageIsClosed(t *testing.T) {
	site := pagesSite(t, map[string]string{
		"/noopener": `<!doctype html><title>noopener</title>
			<button onclick="window.open('/opened', '_blank', 'noopener')">Open</button>`,
		"/noreferrer": `<!doctype html><title>noreferrer</title>
			<button onclick="window.open('/opened', '_blank', 'noreferrer')">Open</button>`,
		"/rel": `<!doctype html><title>rel</title><a href="/opened" target="_blank" rel="noopener">Open</a>`,
		"/framing": `<!doctype html><title>framing</title>
			<iframe src="{other}/inner" width="400" height="200"></iframe>`,
		"/inner":  `<!doctype html><title>inner</title><button onclick="window.open('/opened')">Open</button>`,
		"/opened": `<!doctype html><title>opened</title>`,
		"/plain":  `<!doctype html><title>plain</title><button>Stay</button>`,
	})
	policy := admitting(site)
	policy.Loopback = append(policy.Loopback, otherHost(site))
	driver, conn := watchedBrowser(t, policy)
	ctx, cancel := context.WithTimeout(context.Background(), 4*time.Minute)
	defer cancel()

	// A startup page closed by mistake leaves the first Open waiting 15s for the browser's window.
	asked := time.Now()
	kept, err := driver.Open(ctx, browser.OpenRequest{URL: site.origin() + "/plain"})
	if err != nil {
		t.Fatalf("open: %v", err)
	}
	if took := time.Since(asked); took >= 15*time.Second {
		t.Errorf("the first open took %s", took)
	}

	for _, path := range []string{"/noopener", "/noreferrer", "/rel", "/framing"} {
		t.Run(path[1:], func(t *testing.T) {
			session, err := driver.Open(ctx, browser.OpenRequest{URL: site.origin() + path})
			if err != nil {
				t.Fatalf("open: %v", err)
			}
			defer func() { _ = driver.Close(ctx, session.ID) }()
			before := pageTargets(t, ctx, conn)

			// Polled, because a cross-site frame arrives after its page does.
			var ref string
			for deadline := time.Now().Add(15 * time.Second); ref == ""; {
				snapshot, err := driver.Snapshot(ctx, session.ID, browser.SnapshotRequest{})
				if err != nil {
					t.Fatalf("snapshot: %v", err)
				}
				for _, element := range snapshot.Elements {
					if element.Name == "Open" && element.Ref != "" {
						ref = element.Ref
					}
				}
				if ref == "" {
					if time.Now().After(deadline) {
						t.Fatalf("no control called Open: %+v", snapshot.Elements)
					}
					time.Sleep(500 * time.Millisecond)
				}
			}

			result, err := driver.Act(ctx, session.ID, browser.Action{Kind: browser.ActionClick, Ref: ref})
			if err != nil {
				t.Fatalf("act: %v", err)
			}
			stoppedWindow(t, result)
			// A link whose URL the snapshot shows has somewhere better to send the agent.
			if path == "/rel" && result.Refusal != nil &&
				(result.Refusal.Next != browser.NextGoto || !strings.Contains(result.Refusal.Detail,
					"use goto with the URL shown for this link in the snapshot")) {
				t.Errorf("next %q detail %q, want goto and its advice", result.Refusal.Next, result.Refusal.Detail)
			}
			if site.reached("GET /opened", settle) {
				t.Error("the new window reached the server")
			}
			samePages(t, ctx, conn, before)
		})
	}

	// The first session's tab was made by Open and has outlived everything above.
	if _, err := driver.Snapshot(ctx, kept.ID, browser.SnapshotRequest{}); err != nil {
		t.Errorf("the tab made by Open is gone: %v", err)
	}
}

func init() {
	checksPages["/covered-button"] = `<button onclick="hit('save')">Save</button>
		<div id=wall style="position:fixed; inset:0; background:rgba(0,0,0,.5)">
		<div style="margin:300px auto; width:300px; background:#fff">We use cookies
		<button onclick="wall.remove()">No thanks</button></div></div>`
}

// TestAClickRefusedAsCoveredCanBeRepeated: a click refused because a layer covers it, the layer closed
// by the ref the next reading gives it, and the same click repeated, ending in the page's own word
// that it landed.
func TestAClickRefusedAsCoveredCanBeRepeated(t *testing.T) {
	c := checkingOn(t, "/covered-button")
	save := refFor(t, c.read(browser.SnapshotRequest{}), "Save")

	c.underLayer(c.click(save))

	walled := c.read(browser.SnapshotRequest{})
	c.done(c.click(overlayRef(t, walled, "No thanks")))

	c.noOverlay()
	c.done(c.click(save))
	c.hit("save")
}
