package chrome

import (
	"context"
	"encoding/json"
	"fmt"

	"nucleosbrowser/browser"
	"nucleosbrowser/cdp"
)

// This file makes a click a real CLICK: mousemove, mousedown and mouseup through
// Input.dispatchMouseEvent, trusted. Do not go back to `this.click()`, which fires one synthetic
// `click` and no `mousemove`, `pointerdown` or `mousedown`.
//
// # Why
//
// Many modern components (menus, dropdowns, popovers, headless UI libraries) open on `pointerdown`
// or `mousedown`. Under `this.click()` none opened, the act reported DONE and the reading showed
// the menu closed: an agent concluding the button is broken.
//
// Hover comes back with it and without a new verb: moving the pointer to the element before
// pressing fires mouseover and mouseenter, so a hover menu is open by the time the press lands.
//
// # Why it can refuse
//
// `this.click()` worked on things a person could not click: an element of zero size, behind a
// cookie banner, or scrolled out of the viewport. A real mouse event lands at a POINT, so the point
// has to be found, and those failures can be said out loud ("the consent banner is on top of it")
// instead of being reported as done.
type aim struct {
	X       float64 `json:"x"`
	Y       float64 `json:"y"`
	Sized   bool    `json:"sized"`
	Reached bool    `json:"reached"`
	OnTop   string  `json:"on_top"`
}

// aimQuestion brings the element into view and reports where a click would land and what it would
// hit. A raw string, so there is no backtick anywhere inside it.
//
// `behavior: 'instant'` is load-bearing: the default respects a page's `scroll-behavior: smooth`,
// and a rectangle measured while the page is still gliding is for somewhere the element is about to
// stop being.
//
// The reachability walk climbs parents AND shadow hosts: elementFromPoint returns the host for
// anything inside a shadow root, so a plain `contains` check would call every web component
// obscured.
const aimQuestion = `function() {
  this.scrollIntoView({block: 'center', inline: 'center', behavior: 'instant'});
  const box = this.getBoundingClientRect();
  const sized = box.width > 0 && box.height > 0;
  const x = box.left + box.width / 2;
  const y = box.top + box.height / 2;
  const describe = (el) => {
    if (!el) { return 'nothing at all'; }
    const said = (el.getAttribute('aria-label') || el.textContent || '').trim().replace(/\s+/g, ' ').slice(0, 60);
    return el.tagName.toLowerCase() + (said ? ' "' + said + '"' : '');
  };
  const within = (hit) => {
    if (!hit) { return false; }
    if (this.contains(hit) || hit.contains(this)) { return true; }
    let node = hit;
    while (node) {
      if (node === this) { return true; }
      const root = node.getRootNode ? node.getRootNode() : null;
      node = node.parentNode || (root && root.host) || null;
    }
    return false;
  };
  const hit = sized ? document.elementFromPoint(x, y) : null;
  const reached = within(hit);
  return JSON.stringify({
    x: x, y: y, sized: sized, reached: reached,
    on_top: reached ? '' : describe(hit),
  });
}`

// click presses the mouse where the element actually is.
func (d *Driver) click(ctx context.Context, entry *session, on cdp.SessionID, objectID string) (*browser.Refusal, error) {
	// The panel's pellicle covers the page in agent mode, so both the aim check and the mouse events
	// would land on it. Hidden before the first and restored on every path out, on a detached context
	// so a cancelled act cannot leave the person's panel invisible.
	defer d.hidePanel(ctx, entry)()
	answer, err := d.callOnValue(ctx, on, objectID, aimQuestion, "")
	if err != nil {
		return nil, err
	}
	var where aim
	if err := json.Unmarshal([]byte(answer), &where); err != nil {
		return nil, fmt.Errorf("asking the page where the element is: %w", err)
	}

	if !where.Sized {
		return &browser.Refusal{
			Consequence: browser.ConsequenceNotApplicable,
			Detail: "that element has no size on the page, so there is nowhere to click it; it is" +
				" hidden or collapsed, and something has to open it first",
		}, nil
	}
	// The panel covers the right edge of a visible window, and a click there would land on it and not
	// on the page. Checked before anything is sent, and before the generic "on top" refusal, so
	// the detail names the panel.
	if refusal := d.panelStrip(ctx, entry, where.X); refusal != nil {
		return refusal, nil
	}

	if !where.Reached {
		return &browser.Refusal{
			Consequence: browser.ConsequenceNotApplicable,
			Detail: fmt.Sprintf("%s is on top of it, so a click there would hit that instead;"+
				" deal with what is covering it first", where.OnTop),
		}, nil
	}

	// Three events and in this order, because that is the sequence a page listens for. The move
	// fires mouseover and mouseenter, so a hover menu is open by the time the press arrives.
	for _, event := range []map[string]any{
		{"type": "mouseMoved", "x": where.X, "y": where.Y, "button": "none", "buttons": 0},
		{"type": "mousePressed", "x": where.X, "y": where.Y, "button": "left", "buttons": 1, "clickCount": 1},
		{"type": "mouseReleased", "x": where.X, "y": where.Y, "button": "left", "buttons": 0, "clickCount": 1},
	} {
		if _, err := d.conn.Call(ctx, on, "Input.dispatchMouseEvent", event); err != nil {
			return nil, fmt.Errorf("clicking: %w", err)
		}
	}
	return nil, nil
}

// Widths of the panel's strip in css pixels: open, and collapsed to its handle.
const (
	panelStripOpen      = 360
	panelStripCollapsed = 28
)

// panelStrip refuses a click that falls inside the panel's strip. Only a visible session has one, and
// when the viewport cannot be read the click goes on: the strip is a courtesy to the agent and the
// panel's own hit test is the real guard.
func (d *Driver) panelStrip(ctx context.Context, entry *session, x float64) *browser.Refusal {
	d.mu.Lock()
	visible := d.visible
	panel := entry.panel
	d.mu.Unlock()
	if !visible || panel == nil {
		return nil
	}
	raw, err := d.conn.Call(ctx, entry.cdp, "Page.getLayoutMetrics", map[string]any{})
	if err != nil {
		return nil
	}
	var metrics struct {
		Viewport struct {
			ClientWidth float64 `json:"clientWidth"`
		} `json:"cssVisualViewport"`
	}
	if json.Unmarshal(raw, &metrics) != nil || metrics.Viewport.ClientWidth <= 0 {
		return nil
	}
	panel.mu.Lock()
	strip := float64(panelStripOpen)
	if panel.collapsed {
		strip = panelStripCollapsed
	}
	panel.mu.Unlock()
	if x < metrics.Viewport.ClientWidth-strip {
		return nil
	}
	return &browser.Refusal{
		Consequence: browser.ConsequenceNotApplicable,
		Detail: "the browser panel covers that point, so a click there would hit the panel and not the" +
			" page; scroll the element away from the right edge first",
	}
}
