//go:build browsergate

package gate_test

import (
	"context"
	"fmt"
	"net/http"
	"net/http/httptest"
	"slices"
	"testing"
	"time"

	"nucleosbrowser/browser"
	"nucleosbrowser/cdp"
	"nucleosbrowser/chrome"
	"nucleosbrowser/fence"
	"nucleosbrowser/launch"
)

// What a refusal under a layer says, word for word: the agent acts on this sentence.
const underLayerDetail = "something is on top of the page; take a snapshot, deal with what `overlay` lists, " +
	"take a new snapshot, then repeat the action"

const layeredForm = `<input aria-label="Name" oninput="hit('typed')">
	<select aria-label="Country" onchange="hit('selected')"><option>France</option><option>Spain</option></select>
	<input aria-label="Search" onkeydown="hit('pressed')">
	<button onclick="dlg.showModal()">Open</button>
	<dialog id=dlg><button onclick="dlg.close()">Close</button></dialog>`

func init() {
	checksPages["/layered-form"] = layeredForm

	checksPages["/dressed-fields"] = `<div style="position:relative; width:200px; height:40px">
		<input aria-label="Email" style="width:200px; height:40px">
		<span style="position:absolute; inset:0">Your email</span></div>
		<div style="position:relative; width:200px; height:40px">
		<select aria-label="Colour" style="width:200px; height:40px; opacity:0"><option>Red</option><option>Blue</option></select>
		<div style="position:absolute; inset:0">drawn choice</div></div>`

	// The layer arrives half way through the job: the first field raises it.
	checksPages["/midway-modal"] = `<input aria-label="First" oninput="dlg.showModal()">
		<input aria-label="Second">
		<dialog id=dlg><p>Subscribe?</p><button onclick="dlg.close()">No thanks</button></dialog>`

	checksPages["/midway-wall"] = `<input aria-label="First" oninput="wall.hidden = false">
		<input aria-label="Second">
		<div id=wall hidden style="position:fixed; inset:0; background:rgba(0,0,0,.5)">
		<div style="margin:300px auto; width:300px; background:#fff">We use cookies
		<button onclick="wall.remove()">No thanks</button></div></div>`

	checksPages["/ordinary"] = `<button>Save</button> <input aria-label="Title">
		<div style="width:90px"><a href="#two" onclick="hit('link')">a long link that wraps</a></div>`

	checksPages["/app-shell"] = `<div style="position:fixed; inset:0; overflow:auto; padding-top:80px">
		<button>Save</button> <input aria-label="Title">
		<div style="width:90px"><a href="#two" onclick="document.querySelector('h1').textContent = 'hit link'">a long link that wraps</a></div>
		</div>`

	checksPages["/consent"] = `<div style="position:fixed; inset:0; background:#ddd">
		<button onclick="parent.postMessage('close', '*')">Accept all</button></div>`

	checksPages["/consent-frame"] = `<input aria-label="Name">
		<iframe src="{{CROSS}}/consent" style="position:fixed; inset:0; width:100%; height:100%; border:0"></iframe>
		<script>addEventListener('message', () => document.querySelector('iframe').remove());</script>`
}

func (c *checking) act(kind browser.ActionKind, ref, text string) browser.ActResult {
	c.t.Helper()
	result, err := c.driver.Act(c.ctx, c.id, browser.Action{Kind: kind, Ref: ref, Text: text})
	if err != nil {
		c.t.Fatalf("%s: %v", kind, err)
	}
	return result
}

// underLayer wants the act refused because of what is on top, with nothing performed.
func (c *checking) underLayer(result browser.ActResult) {
	c.t.Helper()
	c.refused(result, "")
	if result.Refusal.Detail != underLayerDetail {
		c.t.Errorf("detail %q, want %q", result.Refusal.Detail, underLayerDetail)
	}
}

func (c *checking) noOverlay() browser.Snapshot {
	c.t.Helper()
	snapshot := c.read(browser.SnapshotRequest{})
	if snapshot.Overlay != nil {
		c.t.Errorf("an overlay is reported where nothing is on top: %+v in %+v", snapshot.Overlay, snapshot.Elements)
	}
	return snapshot
}

// overlayRef is the ref of the control called name, which `overlay` has to list.
func overlayRef(t *testing.T, snapshot browser.Snapshot, name string) string {
	t.Helper()
	if snapshot.Overlay == nil {
		t.Fatalf("no overlay in the snapshot: %+v", snapshot.Elements)
	}
	ref := refFor(t, snapshot, name)
	if !slices.Contains(snapshot.Overlay.Refs, ref) {
		t.Fatalf("overlay %v does not list %q (%s): %+v", snapshot.Overlay.Refs, name, ref, snapshot.Elements)
	}
	return ref
}

// TestNothingIsTypedBehindALayer: type, select and press with a ref behind a modal dialog are
// refused and the page hears nothing. A field dressed by its own label is not under a layer.
func TestNothingIsTypedBehindALayer(t *testing.T) {
	t.Run("behind a modal", func(t *testing.T) {
		c := checkingOn(t, "/layered-form")
		before := c.read(browser.SnapshotRequest{})
		name := refFor(t, before, "Name")
		country := refFor(t, before, "Country")
		search := refFor(t, before, "Search")
		c.done(c.click(refFor(t, before, "Open")))

		c.underLayer(c.act(browser.ActionType, name, "secret"))
		c.underLayer(c.act(browser.ActionSelect, country, "Spain"))
		c.underLayer(c.act(browser.ActionPress, search, "enter"))

		walled := c.read(browser.SnapshotRequest{})
		c.done(c.click(overlayRef(t, walled, "Close")))
		// The heading keeps the last thing the page heard.
		c.hit("nothing")
	})

	t.Run("dressed fields", func(t *testing.T) {
		c := checkingOn(t, "/dressed-fields")
		snapshot := c.noOverlay()
		c.done(c.act(browser.ActionType, refFor(t, snapshot, "Email"), "a@example.com"))
		c.done(c.act(browser.ActionSelect, refFor(t, snapshot, "Colour"), "Blue"))
	})
}

// TestTheAgentCanClearALayerAndGoOn is the whole cycle: refused, a snapshot that says what is on
// top, close it, a new snapshot, the same act again, done.
func TestTheAgentCanClearALayerAndGoOn(t *testing.T) {
	for _, path := range []string{"/midway-modal", "/midway-wall"} {
		t.Run(path[1:], func(t *testing.T) {
			c := checkingOn(t, path)
			before := c.noOverlay()
			second := refFor(t, before, "Second")
			c.done(c.act(browser.ActionType, refFor(t, before, "First"), "one"))

			c.underLayer(c.act(browser.ActionType, second, "two"))

			walled := c.read(browser.SnapshotRequest{})
			c.done(c.click(overlayRef(t, walled, "No thanks")))

			after := c.noOverlay()
			c.done(c.act(browser.ActionType, refFor(t, after, "Second"), "two"))

			last := c.read(browser.SnapshotRequest{})
			if !slices.ContainsFunc(last.Elements, func(e browser.Element) bool {
				return e.Name == "Second" && e.Value == "two"
			}) {
				t.Errorf("Second does not hold what was typed: %+v", last.Elements)
			}
		})
	}
}

// TestAPlainPageHasNoOverlay: neither an ordinary page nor an application drawn inside one
// full-window fixed container has something on top, and a link broken over two lines is clickable.
func TestAPlainPageHasNoOverlay(t *testing.T) {
	for _, path := range []string{"/ordinary", "/app-shell"} {
		t.Run(path[1:], func(t *testing.T) {
			c := checkingOn(t, path)
			snapshot := c.noOverlay()
			c.done(c.act(browser.ActionType, refFor(t, snapshot, "Title"), "hello"))
			c.done(c.click(refFor(t, snapshot, "a long link that wraps")))
			c.hit("link")
			c.noOverlay()
		})
	}
}

// TestThePanelIsNotALayer: in a visible session, with the chat panel on the page, the verbs that
// look for layers go through and no overlay is reported.
func TestThePanelIsNotALayer(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "text/html; charset=utf-8")
		fmt.Fprint(w, checksHead+layeredForm)
	}))
	t.Cleanup(server.Close)

	policy := fence.Policy{Profile: fence.Ephemeral, Loopback: []string{server.URL}}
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

	ctx, cancel := context.WithTimeout(context.Background(), 90*time.Second)
	t.Cleanup(cancel)
	conn := cdp.NewPipe(process.Pipe())
	t.Cleanup(func() { _ = conn.Close() })
	driver, err := chrome.Connect(ctx, conn, policy)
	if err != nil {
		t.Fatalf("attaching the fence: %v", err)
	}
	driver.MakeVisible(proxy.SetPerson)
	url := server.URL + "/"
	session, err := driver.Open(ctx, browser.OpenRequest{URL: url})
	if err != nil {
		t.Fatalf("open: %v", err)
	}

	watched := attachTo(t, conn, url)
	deadline := time.Now().Add(10 * time.Second)
	for string(evaluate(t, conn, watched, `!!document.querySelector("nucleos-panel")`)) != "true" {
		if time.Now().After(deadline) {
			t.Fatal("no panel after 10s")
		}
		time.Sleep(200 * time.Millisecond)
	}

	c := &checking{t: t, ctx: ctx, driver: driver, id: session.ID}
	snapshot := c.noOverlay()
	c.done(c.act(browser.ActionType, refFor(t, snapshot, "Name"), "hello"))
	c.done(c.act(browser.ActionSelect, refFor(t, snapshot, "Country"), "Spain"))
	c.done(c.act(browser.ActionPress, refFor(t, snapshot, "Search"), "enter"))
	c.noOverlay()
}

// Criterion 35 / section 9: a layer that is not modal covers a control whatever its kind is, and
// wherever in this process it sits. Each page has nothing else under its wall.
func TestALayerOverAnyKindOfControlIsListed(t *testing.T) {
	const wall = `<div id=wall style="position:fixed; inset:0; background:rgba(0,0,0,.5)">
		<button style="margin:300px" onclick="wall.remove()">No thanks</button></div>`
	for name, control := range map[string]string{
		"editable": `<div contenteditable style="width:200px; height:30px">x</div>`,
		"summary":  `<details><summary>More</summary>x</details>`,
		"textbox":  `<div role=textbox style="width:200px; height:30px">x</div>`,
		"combobox": `<div role=combobox style="width:200px; height:30px">x</div>`,
		"menuitem": `<div role=menuitem>x</div>`,
		"tab":      `<div role=tab>x</div>`,
		"switch":   `<div role=switch>x</div>`,
		"radio":    `<div role=radio>x</div>`,
		"option":   `<div role=option>x</div>`,
		"tabindex": `<div tabindex=0>x</div>`,
		"framed":   `<iframe srcdoc="<button>Inside</button>" style="width:300px; height:80px"></iframe>`,
	} {
		path := "/walled-" + name
		checksPages[path] = control + wall
		t.Run(name, func(t *testing.T) {
			c := checkingOn(t, path)
			snapshot := c.read(browser.SnapshotRequest{})
			c.done(c.click(overlayRef(t, snapshot, "No thanks")))
			c.noOverlay()
		})
	}
}

// TestAConsentFrameCanBeCleared:a consent wall that is a cross-site frame. What is inside the
// frame is what `overlay` lists, and clicking it takes the wall away.
func TestAConsentFrameCanBeCleared(t *testing.T) {
	c := checkingOn(t, "/consent-frame")
	before := c.framed("Accept all")
	name := refFor(t, before, "Name")

	c.underLayer(c.act(browser.ActionType, name, "hello"))

	walled := c.read(browser.SnapshotRequest{})
	c.done(c.click(overlayRef(t, walled, "Accept all")))

	deadline := time.Now().Add(15 * time.Second)
	after := c.read(browser.SnapshotRequest{})
	for hasName(after, "Accept all") && time.Now().Before(deadline) {
		time.Sleep(500 * time.Millisecond)
		after = c.read(browser.SnapshotRequest{})
	}
	if after.Overlay != nil {
		t.Errorf("the frame is gone and there is still an overlay: %+v", after.Overlay)
	}
	c.done(c.act(browser.ActionType, refFor(t, after, "Name"), "hello"))
}
