package chrome

import (
	"context"
	"encoding/json"
	"fmt"
	"math"
	"time"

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
	X        float64 `json:"x"`
	Y        float64 `json:"y"`
	Sized    bool    `json:"sized"`
	Reached  bool    `json:"reached"`
	Disabled bool    `json:"disabled"`
	// Layered says what keeps the point from the element is a layer. See overlay.go.
	Layered bool `json:"layered"`
}

// aimQuestion reports where a click would land and whether it would reach `this`. A raw string, so
// there is no backtick anywhere inside it.
//
// With no argument `this` is the element being clicked: it is brought into view and the point is the
// centre of its first client rect that has an area (the middle of a wrapped link's bounding box is
// mostly not the link). With an argument `this` is an iframe, the argument is a point inside its
// document, and the question is whether that point, seen from out here, is still the iframe.
//
// `behavior: 'instant'` is load-bearing: the default respects a page's `scroll-behavior: smooth`,
// and a rectangle measured while the page is still gliding is for somewhere the element is about to
// stop being.
//
// The hit test starts at the deepest node at the point, entering the shadow roots `this` itself sits
// in (held from inside, so closed ones too). It passes only if walking up from there through parents
// and shadow hosts reaches `this`, something assigned to a slot inside it, or a label of it. An
// ANCESTOR of `this` under the point does not pass: that is something drawn over it.
const aimQuestion = `function(inner) {` + layerHelpers + `
  const own = !inner;
  const scroll = () => this.scrollIntoView({block: 'center', inline: 'center', behavior: 'instant'});
  const measure = () => {
    const rect = Array.from(this.getClientRects()).find((r) => r.width > 0 && r.height > 0);
    if (!rect) { return null; }
    if (own) { return {x: rect.left + rect.width / 2, y: rect.top + rect.height / 2}; }
    const at = JSON.parse(inner);
    const style = getComputedStyle(this);
    return {
      x: rect.left + this.clientLeft + parseFloat(style.paddingLeft) + at.x,
      y: rect.top + this.clientTop + parseFloat(style.paddingTop) + at.y,
    };
  };
  if (own) { scroll(); }
  let point = measure();
  if (point && !own && (point.x < 0 || point.y < 0 || point.x >= innerWidth || point.y >= innerHeight)) {
    scroll();
    point = measure();
  }
  if (!point) { return JSON.stringify({x: 0, y: 0, sized: false, reached: false}); }

  const reaches = (element) => {
    const roots = new Map();
    for (let root = element.getRootNode(); root && root.host; root = root.host.getRootNode()) {
      roots.set(root.host, root);
    }
    let hit = element.ownerDocument.elementFromPoint(point.x, point.y);
    while (hit && roots.has(hit)) {
      const deeper = roots.get(hit).elementFromPoint(point.x, point.y);
      if (!deeper || deeper === hit) { break; }
      hit = deeper;
    }
    const slotted = new Set();
    const slots = Array.from(element.querySelectorAll('slot'));
    if (element.tagName === 'SLOT') { slots.push(element); }
    for (const slot of slots) {
      for (const node of slot.assignedNodes({flatten: true})) { slotted.add(node); }
    }
    // Text slotted straight from a host (<my-btn>Save</my-btn>) is hit-tested as the HOST. It is
    // the element's only when the point is on that text and the host draws no pseudo-element, which
    // would be reported the same way.
    const drawn = (pseudo) => !['none', 'normal'].includes(getComputedStyle(hit, pseudo).content);
    for (const node of slotted) {
      if (node.nodeType !== 3 || node.parentNode !== hit || drawn('::before') || drawn('::after')) { continue; }
      const range = element.ownerDocument.createRange();
      range.selectNodeContents(node);
      if (Array.from(range.getClientRects()).some((r) => point.x >= r.left && point.x < r.right &&
          point.y >= r.top && point.y < r.bottom)) { return true; }
    }
    let interactive = false;
    for (let node = hit; node; node = node.parentNode || node.host) {
      if (node === element || slotted.has(node)) { return true; }
      // A link or a button inside a label takes the click itself; the control never hears of it.
      if (node.tagName === 'LABEL' && node.control === element && !interactive) { return true; }
      if (node.matches && node.matches('a[href], button, input, select, textarea')) { interactive = true; }
    }
    return false;
  };
  const at = {x: point.x, y: point.y};
  let reached = reaches(this);
  let layered = !reached && !!layerOver(this, point.x, point.y);
  // A frame that lives in this same process is reached through its own frame element.
  for (let win = this.ownerDocument.defaultView; !layered && win && win.frameElement; win = win.parent) {
    const frame = win.frameElement;
    const rect = frame.getBoundingClientRect();
    const style = win.parent.getComputedStyle(frame);
    point = {
      x: rect.left + frame.clientLeft + parseFloat(style.paddingLeft) + point.x,
      y: rect.top + frame.clientTop + parseFloat(style.paddingTop) + point.y,
    };
    const through = reaches(frame);
    reached = reached && through;
    layered = !through && !!layerOver(frame, point.x, point.y);
  }
  return JSON.stringify({
    x: at.x, y: at.y, sized: true, reached: reached, layered: layered,
    disabled: own && (` + disabledTest + `)(this),
  });
}`

// Aiming again: how many times a target that moved is followed, how far is still the same place (a
// hover effect lifts a button by a pixel or two), and how long a page is given to settle.
const (
	aimAttempts  = 3
	aimTolerance = 2.0
	aimSettle    = 100 * time.Millisecond
)

// sight is one measurement: the point in the target's own viewport, where the mouse events go, and
// the same point seen from the top of the page.
type sight struct {
	x, y       float64
	topX, topY float64
}

func (s sight) near(other sight) bool {
	return math.Abs(s.x-other.x) <= aimTolerance && math.Abs(s.y-other.y) <= aimTolerance &&
		math.Abs(s.topX-other.topX) <= aimTolerance && math.Abs(s.topY-other.topY) <= aimTolerance
}

func declinedClick(detail string) *browser.Refusal {
	return &browser.Refusal{Consequence: browser.ConsequenceNotApplicable, Detail: detail}
}

// What is on top is named by the page's own text, so it is never repeated here.
const coveredDetail = "something is on top of the page; take a snapshot, deal with what `overlay` lists," +
	" take a new snapshot, then repeat the action"

// climbed is one measurement taken up through the documents above the element.
type climbed struct {
	// target is what the element's own document answered.
	target aim
	seen   sight
	// covered says the point did not get through; holder is then the frame it was stopped at, and is
	// zero when that was the element itself.
	covered bool
	holder  nodeKey
	// unlocated says a frame above could not be found, so nothing above it was asked.
	unlocated bool
}

// climb measures the element and tests the point in its document and in every document above it,
// stopping at the first one `covered` says the point is covered in.
func (d *Driver) climb(ctx context.Context, entry *session, on cdp.SessionID, objectID string, covered func(aim) bool) (climbed, error) {
	ask := func(on cdp.SessionID, objectID, inner string) (aim, error) {
		var where aim
		answer, err := d.callOnValue(ctx, on, objectID, aimQuestion, inner)
		if err != nil {
			return where, err
		}
		if err := json.Unmarshal([]byte(answer), &where); err != nil {
			return where, fmt.Errorf("asking the page where the element is: %w", err)
		}
		return where, nil
	}

	where, err := ask(on, objectID, "")
	if err != nil {
		return climbed{}, err
	}
	out := climbed{target: where, seen: sight{x: where.X, y: where.Y, topX: where.X, topY: where.Y}}
	if where.Disabled || !where.Sized {
		return out, nil
	}
	if covered(where) {
		out.covered = true
		return out, nil
	}

	// Up through the frames of other processes: each level asks its own document whether the point
	// is still the frame holding the level below.
	for level, depth := on, 0; level != entry.cdp; depth++ {
		d.mu.Lock()
		info, known := entry.frames[level]
		d.mu.Unlock()
		var owner int64
		if known && depth < frameDepth {
			owner, known = d.frameOwner(ctx, info.parent, info.target)
		} else {
			known = false
		}
		if !known {
			out.unlocated = true
			return out, nil
		}
		frame, err := d.resolve(ctx, nodeKey{session: info.parent, backend: owner})
		if err != nil {
			return climbed{}, err
		}
		inner, err := json.Marshal(map[string]float64{"x": out.seen.topX, "y": out.seen.topY})
		if err != nil {
			return climbed{}, err
		}
		above, err := ask(info.parent, frame, string(inner))
		if err != nil {
			return climbed{}, err
		}
		out.seen.topX, out.seen.topY = above.X, above.Y
		if covered(above) {
			out.covered, out.holder = true, nodeKey{session: info.parent, backend: owner}
			return out, nil
		}
		level = info.parent
	}
	return out, nil
}

// sightOf is where a click on the element would go, or why it cannot go there.
func (d *Driver) sightOf(ctx context.Context, entry *session, on cdp.SessionID, objectID string, target nodeKey) (sight, *browser.Refusal, error) {
	measured, err := d.climb(ctx, entry, on, objectID, func(where aim) bool { return !where.Reached })
	if err != nil {
		return sight{}, nil, err
	}
	switch {
	case measured.target.Disabled:
		return sight{}, disabledRefusal(), nil
	case !measured.target.Sized:
		return sight{}, declinedClick("that element has no size on the page, so there is nowhere to" +
			" click it; it is hidden or collapsed, and something has to open it first"), nil
	case measured.unlocated:
		return sight{}, declinedClick("the frame that element is in cannot be located in the page," +
			" so there is no telling what is drawn over it"), nil
	}
	seen := measured.seen

	// The panel covers the right edge of a visible window, and a click there would land on it and not
	// on the page. Checked before the generic "on top" refusal, so the detail names the panel.
	if refusal := d.panelStrip(ctx, entry, seen.topX); refusal != nil {
		return sight{}, refusal, nil
	}
	if measured.covered {
		d.noteCovered(entry, measured.holder, target)
		return sight{}, declinedClick(coveredDetail), nil
	}
	return seen, nil, nil
}

// click presses the mouse where the element actually is. `arm` opens the write window, and is called
// only once nothing is left to refuse the press.
func (d *Driver) click(ctx context.Context, entry *session, on cdp.SessionID, objectID string, target nodeKey, arm func()) (*browser.Refusal, error) {
	// The panel's pellicle covers the page in agent mode, so both the aim check and the mouse events
	// would land on it. Hidden before the first and restored on every path out, on a detached context
	// so a cancelled act cannot leave the person's panel invisible.
	defer d.hidePanel(ctx, entry)()

	at, refusal, err := d.sightOf(ctx, entry, on, objectID, target)
	if refusal != nil || err != nil {
		return refusal, err
	}
	// The move fires mouseover and mouseenter, so a hover menu is open by the time the press arrives,
	// and so is whatever the page chooses to put in the way: measured again afterwards.
	for attempt := 1; ; attempt++ {
		// Not a gesture: it changes nothing a person would call done.
		if _, err := d.conn.Call(ctx, on, "Input.dispatchMouseEvent", map[string]any{
			"type": "mouseMoved", "x": at.x, "y": at.y, "button": "none", "buttons": 0,
		}); err != nil {
			return nil, fmt.Errorf("clicking: %w", err)
		}
		again, refusal, err := d.sightOf(ctx, entry, on, objectID, target)
		if refusal != nil || err != nil {
			return refusal, err
		}
		still := again.near(at)
		at = again
		if still {
			break
		}
		if attempt > aimAttempts {
			return declinedClick("that element keeps moving, so there is no point on the page that is" +
				" safely it; wait for the page to settle"), nil
		}
		select {
		case <-ctx.Done():
			return nil, ctx.Err()
		case <-time.After(aimSettle):
		}
	}

	arm()
	for _, event := range []map[string]any{
		{"type": "mousePressed", "x": at.x, "y": at.y, "button": "left", "buttons": 1, "clickCount": 1},
		{"type": "mouseReleased", "x": at.x, "y": at.y, "button": "left", "buttons": 0, "clickCount": 1},
	} {
		if _, err := d.gesture(ctx, on, "Input.dispatchMouseEvent", event); err != nil {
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
