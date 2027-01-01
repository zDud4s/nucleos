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

// The pages say what happened to them in a heading, because a reading is the only thing that comes
// back from a fenced browser: `hit <name>` is the last thing that took a click.
const checksHead = `<!doctype html><title>checks</title><body style="margin:0">
<h1 id=log>hit nothing</h1>
<script>function hit(name) { document.getElementById('log').textContent = 'hit ' + name; }</script>`

var checksPages = map[string]string{
	"/reused": `<button onclick="hit('reorder'); victim.textContent = 'Delete Bob'">Reorder</button>
		<button id=victim onclick="hit('victim')">Delete Alice</button>`,

	"/removed": `<button onclick="hit('remove'); victim.remove()">Remove</button>
		<button id=victim onclick="hit('victim')">Delete Alice</button>`,

	"/shadows": `<div id=open></div><div id=closed></div>
		<div id=slotted><button onclick="hit('slotted')">Slotted button</button></div>
		<div id=inner><span>Slot text</span></div>
		<div id=bare>Save changes</div>
		<style>#bareveiled { position: relative; display: inline-block }
		#bareveiled::after { content: ''; position: absolute; inset: 0 }</style>
		<div id=bareveiled>Discard draft</div>
		<label style="position:relative; display:inline-block; width:200px; height:30px">
			<input type=checkbox style="width:20px; height:20px" aria-label="Accept terms" onclick="hit('terms')">
			<span style="position:absolute; inset:0">label text</span>
		</label>
		<div style="position:relative; display:inline-block">
			<button onclick="hit('covered')">Covered button</button>
			<div style="position:absolute; inset:0"></div>
		</div>
		<div id=veiled><button onclick="hit('veiled')">Veiled slot button</button></div>
		<script>
		const shadow = (id, mode, html) => { document.getElementById(id).attachShadow({mode}).innerHTML = html; };
		shadow('open', 'open', '<button onclick="hit(\'open\')">Open shadow button</button>');
		shadow('closed', 'closed', '<button onclick="hit(\'closed\')">Closed shadow button</button>');
		shadow('slotted', 'open', '<div><slot></slot></div>');
		shadow('inner', 'closed', '<button onclick="hit(\'inner\')"><slot></slot></button>');
		shadow('bare', 'open', '<button onclick="hit(\'bare\')"><slot></slot></button>');
		shadow('bareveiled', 'open', '<button onclick="hit(\'bareveiled\')"><slot></slot></button>');
		shadow('veiled', 'open','<div style="position:relative; display:inline-block"><slot></slot>' +
			'<div style="position:absolute; inset:0"></div></div>');
		</script>`,

	"/disabled": `<button disabled onclick="hit('plain')">Plain off</button>
		<fieldset disabled><button onclick="hit('set')">Set off</button></fieldset>
		<button aria-disabled="true" onclick="hit('aria')">Aria off</button>`,

	"/cover-later": `<button onclick="cover()">Raise cover</button>
		<button onclick="hit('target')">Target</button>
		<script>
		function cover() {
			const layer = document.createElement('div');
			layer.style.cssText = 'position:fixed; inset:0';
			layer.onclick = () => hit('cover');
			document.body.append(layer);
		}
		</script>`,

	"/cover-on-hover": `<button id=target onclick="hit('target')">Target</button>
		<script>
		target.addEventListener('mouseover', () => {
			const layer = document.createElement('div');
			layer.style.cssText = 'position:fixed; inset:0';
			layer.onclick = () => hit('cover');
			document.body.append(layer);
		}, {once: true});
		</script>`,

	"/cover-ancestor": `<style>#wrap { position: relative } #wrap::after { content: ''; position: absolute; inset: 0 }</style>
		<div id=wrap onclick="hit('wrap')"><button onclick="event.stopPropagation(); hit('target')">Target</button></div>`,

	// The banner arrives when the pointer does, which is after the first measure, and it moves the
	// decoy to where the target was.
	"/shift": `<div id=list>
		<button style="display:block; width:200px; height:60px" onclick="hit('delete')">Delete all</button>
		<button id=keep style="display:block; width:200px; height:60px" onclick="hit('keep')">Keep</button>
		</div>
		<script>
		keep.addEventListener('mouseover', () => {
			const banner = document.createElement('div');
			banner.style.height = '60px';
			list.prepend(banner);
		}, {once: true});
		</script>`,

	"/frame-inner": `<button onclick="this.textContent = 'Pressed'">Inside</button>`,

	// {{CROSS}} is this server under its other name. The frame is cross-site on purpose: a reading
	// carries the inside of a frame only when the frame has a process of its own.
	"/framed": `<iframe src="{{CROSS}}/frame-inner" style="width:300px; height:100px"></iframe>`,

	"/framed-covered": `<div style="position:relative; width:300px; height:100px">
		<iframe src="{{CROSS}}/frame-inner" style="width:300px; height:100px"></iframe>
		<div style="position:absolute; inset:0" onclick="hit('cover')"></div></div>`,
}

// checking opens one of checksPages in a fenced browser.
type checking struct {
	t      *testing.T
	ctx    context.Context
	driver *chrome.Driver
	id     browser.SessionID
}

func checkingOn(t *testing.T, path string) *checking {
	t.Helper()
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		page, known := checksPages[r.URL.Path]
		if !known {
			http.NotFound(w, r)
			return
		}
		w.Header().Set("Content-Type", "text/html; charset=utf-8")
		if r.URL.Path == "/frame-inner" {
			fmt.Fprint(w, "<!doctype html><title>inner</title><body>"+page)
			return
		}
		cross := "http://" + strings.Replace(r.Host, "127.0.0.1", "localhost", 1)
		fmt.Fprint(w, checksHead+strings.ReplaceAll(page, "{{CROSS}}", cross))
	}))
	t.Cleanup(server.Close)

	local := &site{Server: server, arrived: make(chan string, 128)}
	policy := admitting(local)
	policy.Loopback = append(policy.Loopback, otherHost(local))
	driver, _ := fenced(t, policy)
	ctx, cancel := context.WithTimeout(context.Background(), 90*time.Second)
	t.Cleanup(cancel)
	session, err := driver.Open(ctx, browser.OpenRequest{URL: server.URL + path})
	if err != nil {
		t.Fatalf("open: %v", err)
	}
	return &checking{t: t, ctx: ctx, driver: driver, id: session.ID}
}

func (c *checking) read(req browser.SnapshotRequest) browser.Snapshot {
	c.t.Helper()
	snapshot, err := c.driver.Snapshot(c.ctx, c.id, req)
	if err != nil {
		c.t.Fatalf("snapshot: %v", err)
	}
	return snapshot
}

func (c *checking) click(ref string) browser.ActResult {
	c.t.Helper()
	result, err := c.driver.Act(c.ctx, c.id, browser.Action{Kind: browser.ActionClick, Ref: ref})
	if err != nil {
		c.t.Fatalf("act: %v", err)
	}
	return result
}

// hit asserts what the page says last took a click.
func (c *checking) hit(name string) {
	c.t.Helper()
	snapshot := c.read(browser.SnapshotRequest{})
	if !says(snapshot, "hit "+name) {
		c.t.Errorf("the page does not say `hit %s`: %+v", name, snapshot.Elements)
	}
}

func (c *checking) done(result browser.ActResult) {
	c.t.Helper()
	if result.Outcome != browser.OutcomeDone {
		c.t.Fatalf("refused: %+v", result.Refusal)
	}
}

func (c *checking) refused(result browser.ActResult, why browser.Consequence) {
	c.t.Helper()
	if result.Outcome != browser.OutcomeRefused {
		c.t.Fatalf("not refused: %+v", result)
	}
	if result.Performed != browser.PerformedNo || result.Refusal.Next != browser.NextSnapshot {
		c.t.Errorf("performed %q next %q, want no and snapshot", result.Performed, result.Refusal.Next)
	}
	if why != "" && result.Refusal.Consequence != why {
		c.t.Errorf("consequence %q, want %q: %s", result.Refusal.Consequence, why, result.Refusal.Detail)
	}
}

// TestAReusedNodeIsNotClicked. The node the agent was shown as "Delete Alice" now reads "Delete Bob",
// and a reading that did not carry it happened in between.
func TestAReusedNodeIsNotClicked(t *testing.T) {
	c := checkingOn(t, "/reused")
	first := c.read(browser.SnapshotRequest{})
	alice := findRef(t, first, "Delete Alice")
	c.done(c.click(findRef(t, first, "Reorder")))
	if cut := c.read(browser.SnapshotRequest{Find: "Reorder"}); says(cut, "Delete") {
		t.Fatalf("the reading in between carried the button, so this proves nothing: %+v", cut.Elements)
	}

	result := c.click(alice)
	c.refused(result, browser.ConsequenceStaleRef)
	if result.Refusal != nil && strings.Contains(result.Refusal.Detail, "Bob") {
		t.Errorf("the refusal carries page text: %q", result.Refusal.Detail)
	}
	if changes := c.read(browser.SnapshotRequest{ChangesOnly: true}); !says(changes, "Delete Bob") {
		t.Errorf("the new name was not said: %+v", changes.Elements)
	}
	c.hit("reorder")
}

// TestARemovedNodeIsAStaleRef.
func TestARemovedNodeIsAStaleRef(t *testing.T) {
	c := checkingOn(t, "/removed")
	first := c.read(browser.SnapshotRequest{})
	victim := findRef(t, first, "Delete Alice")
	c.done(c.click(findRef(t, first, "Remove")))

	c.refused(c.click(victim), browser.ConsequenceStaleRef)
	c.hit("remove")
}

// TestAShadowButtonIsReachable. Shadow trees, slots and labels are how a page is built, not layers
// over it; a layer inside them is still a layer.
func TestAShadowButtonIsReachable(t *testing.T) {
	c := checkingOn(t, "/shadows")
	for _, one := range []struct{ name, hit string }{
		{"Open shadow button", "open"},
		{"Closed shadow button", "closed"},
		{"Slotted button", "slotted"},
		{"Slot text", "inner"},
		{"Save changes", "bare"},
		{"Accept terms", "terms"},
	} {
		t.Run(one.hit, func(t *testing.T) {
			sub := *c
			sub.t = t
			sub.done(sub.click(findRef(t, sub.read(browser.SnapshotRequest{}), one.name)))
			sub.hit(one.hit)
		})
	}
	for _, name := range []string{"Covered button", "Veiled slot button", "Discard draft"} {
		t.Run(name, func(t *testing.T) {
			sub := *c
			sub.t = t
			before := sub.read(browser.SnapshotRequest{})
			sub.refused(sub.click(findRef(t, before, name)), "")
			after := sub.read(browser.SnapshotRequest{})
			if says(after, "hit covered") || says(after, "hit veiled") || says(after, "hit bareveiled") {
				t.Errorf("a covered button took the click: %+v", after.Elements)
			}
		})
	}
}

// TestADisabledControlIsNotReportedDone.
func TestADisabledControlIsNotReportedDone(t *testing.T) {
	c := checkingOn(t, "/disabled")
	for _, name := range []string{"Plain off", "Set off", "Aria off"} {
		t.Run(name, func(t *testing.T) {
			sub := *c
			sub.t = t
			ref := findRef(t, sub.read(browser.SnapshotRequest{}), name)
			sub.refused(sub.click(ref), browser.ConsequenceNotApplicable)
			sub.hit("nothing")
		})
	}
}

// TestALayerThatAppearsIsNeverClickedThrough.
func TestALayerThatAppearsIsNeverClickedThrough(t *testing.T) {
	t.Run("between two acts", func(t *testing.T) {
		c := checkingOn(t, "/cover-later")
		first := c.read(browser.SnapshotRequest{})
		target := findRef(t, first, "Target")
		c.done(c.click(findRef(t, first, "Raise cover")))
		c.refused(c.click(target), "")
		c.hit("nothing")
	})
	for name, path := range map[string]string{
		"on the target's mouseover": "/cover-on-hover",
		"an ancestor of the target": "/cover-ancestor",
	} {
		t.Run(name, func(t *testing.T) {
			c := checkingOn(t, path)
			c.refused(c.click(findRef(t, c.read(browser.SnapshotRequest{}), "Target")), "")
			c.hit("nothing")
		})
	}
}

// TestAShiftedButtonIsAimedAgain. A page that moves under the pointer gets the button or nothing,
// never its neighbour.
func TestAShiftedButtonIsAimedAgain(t *testing.T) {
	c := checkingOn(t, "/shift")
	result := c.click(findRef(t, c.read(browser.SnapshotRequest{}), "Keep"))
	if result.Outcome == browser.OutcomeRefused {
		c.hit("nothing")
		return
	}
	c.hit("keep")
}

// framed reads until the inside of the frame has arrived: a cross-site frame attaches and loads in
// its own time.
func (c *checking) framed(name string) browser.Snapshot {
	c.t.Helper()
	deadline := time.Now().Add(30 * time.Second)
	for {
		snapshot := c.read(browser.SnapshotRequest{})
		if says(snapshot, name) || time.Now().After(deadline) {
			return snapshot
		}
		time.Sleep(500 * time.Millisecond)
	}
}

// TestALayerOverAFrameIsSeen. Inside the frame nothing is in the way; the layer is in the page
// around it.
func TestALayerOverAFrameIsSeen(t *testing.T) {
	t.Run("uncovered", func(t *testing.T) {
		c := checkingOn(t, "/framed")
		c.done(c.click(findRef(t, c.framed("Inside"), "Inside")))
		if after := c.framed("Pressed"); !says(after, "Pressed") {
			t.Errorf("the button in the frame did not take the click: %+v", after.Elements)
		}
	})
	t.Run("covered", func(t *testing.T) {
		c := checkingOn(t, "/framed-covered")
		c.refused(c.click(findRef(t, c.framed("Inside"), "Inside")), "")
		c.hit("nothing")
		if after := c.read(browser.SnapshotRequest{}); says(after, "Pressed") {
			t.Errorf("the covered frame took the click: %+v", after.Elements)
		}
	})
}
