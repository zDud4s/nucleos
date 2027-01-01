package chrome

import (
	"context"
	"encoding/json"
	"slices"
	"strconv"

	"nucleosbrowser/browser"
	"nucleosbrowser/cdp"
)

// This file is about LAYERS: what a page puts on top of itself (a consent wall, a modal, a popover).
//
// A layer is the node at a point, or an ancestor of it, that is in the top layer (a modal dialog or
// an open popover), is `position: fixed`, or is `position: absolute` covering at least half of the
// window. Two things are done with one: type, select and press refuse a ref whose point is under a
// layer that does not contain it, and a snapshot says in `overlay` which controls deal with it.
// The sidecar never closes a layer itself: which button is right is the agent's decision.

// layerHelpers is shared by every script that asks about layers. No backtick anywhere inside it.
// The panel's host is skipped in every hit test: the panel is the person's and is never a layer.
const layerHelpers = `
  const up = (node) => node.assignedSlot || node.parentElement || node.getRootNode().host || null;
  const holds = (outer, node) => {
    for (; node; node = up(node)) { if (node === outer) { return true; } }
    return false;
  };
  // The deepest node at the point, entering open shadow roots and the closed ones element sits in.
  const deepest = (doc, element, x, y) => {
    const roots = new Map();
    for (let root = element && element.getRootNode(); root && root.host; root = root.host.getRootNode()) {
      roots.set(root.host, root);
    }
    const top = (root) => root.elementsFromPoint(x, y).find((n) => n.tagName !== 'NUCLEOS-PANEL') || null;
    let hit = top(doc);
    for (let depth = 0; hit && depth < 16; depth++) {
      const root = roots.get(hit) || hit.shadowRoot;
      const deeper = root ? top(root) : null;
      if (!deeper || deeper === hit) { break; }
      hit = deeper;
    }
    return hit;
  };
  const topLayer = (node) => node.matches(':modal') || node.matches(':popover-open');
  const isLayer = (node) => {
    if (topLayer(node)) { return true; }
    const win = node.ownerDocument.defaultView;
    const position = win.getComputedStyle(node).position;
    if (position === 'fixed') { return true; }
    if (position !== 'absolute') { return false; }
    const rect = node.getBoundingClientRect();
    const width = Math.min(rect.right, win.innerWidth) - Math.max(rect.left, 0);
    const height = Math.min(rect.bottom, win.innerHeight) - Math.max(rect.top, 0);
    return width > 0 && height > 0 && width * height * 2 >= win.innerWidth * win.innerHeight;
  };
  const layerOver = (element, x, y) => {
    const hit = deepest(element.ownerDocument, element, x, y);
    if (!hit || holds(element, hit)) { return null; }
    for (let node = hit; node; node = up(node)) {
      if (isLayer(node) && !holds(node, element)) { return node; }
    }
    return null;
  };
`

// overlayScript returns the elements that make up the covering layer, or an empty array. Called on
// an element it looks at what is over that element; called on nothing, at the centre of the window.
// It scrolls nothing and changes nothing.
//
// The group is the layer and the fixed siblings that overlap it (a backdrop and its box are often
// two). It counts only if it is in the top layer or covers at least one control outside itself, so
// an application drawn inside one full-window fixed container has no overlay.
const overlayScript = `function() {` + layerHelpers + `
  const controls = 'a[href], button, input, select, textarea, summary, ' +
    '[contenteditable]:not([contenteditable=false]), [tabindex]:not([tabindex="-1"]), ' +
    '[role=button], [role=link], [role=checkbox], [role=textbox], [role=combobox], [role=menuitem], ' +
    '[role=tab], [role=switch], [role=radio], [role=option]';
  const groupOf = (layer) => {
    const group = [layer];
    const own = layer.getBoundingClientRect();
    for (const other of layer.parentNode ? layer.parentNode.children : []) {
      if (other === layer || other.tagName === 'NUCLEOS-PANEL') { continue; }
      if (layer.ownerDocument.defaultView.getComputedStyle(other).position !== 'fixed') { continue; }
      const rect = other.getBoundingClientRect();
      if (rect.width > 0 && rect.height > 0 && rect.left < own.right && own.left < rect.right &&
          rect.top < own.bottom && own.top < rect.bottom) { group.push(other); }
    }
    return group;
  };
  const coversOutside = (group) => {
    const doc = group[0].ownerDocument;
    const win = doc.defaultView;
    // Each root carries where its viewport starts in the layer's, so a control inside a frame of
    // this process is asked about at the point the layer would cover it.
    const roots = [{root: doc, left: 0, top: 0}];
    let asked = 0;
    while (roots.length > 0) {
      const {root, left, top} = roots.shift();
      for (const node of root.querySelectorAll('*')) {
        if (node.tagName === 'NUCLEOS-PANEL') { continue; }
        if (node.shadowRoot) { roots.push({root: node.shadowRoot, left, top}); }
        if (node.tagName === 'IFRAME' && node.contentDocument &&
            !group.some((member) => holds(member, node))) {
          const box = node.getBoundingClientRect();
          const style = node.ownerDocument.defaultView.getComputedStyle(node);
          roots.push({
            root: node.contentDocument,
            left: left + box.left + node.clientLeft + parseFloat(style.paddingLeft),
            top: top + box.top + node.clientTop + parseFloat(style.paddingTop),
          });
        }
        // What the layer is inside of is not something it covers.
        if (!node.matches(controls) ||
            group.some((member) => holds(member, node) || holds(node, member))) { continue; }
        const rect = node.getBoundingClientRect();
        const x = left + rect.left + rect.width / 2;
        const y = top + rect.top + rect.height / 2;
        if (rect.width <= 0 || rect.height <= 0 || x < 0 || y < 0 || x >= win.innerWidth ||
            y >= win.innerHeight) { continue; }
        if (++asked > 500) { return false; }
        const hit = deepest(doc, node, x, y);
        if (hit && group.some((member) => holds(member, hit))) { return true; }
      }
    }
    return false;
  };
  const counted = (from, target) => {
    for (let node = from; node; node = up(node)) {
      if (!isLayer(node) || (target && holds(node, target))) { continue; }
      const group = groupOf(node);
      // A layer over the target of a refusal covers a control by that fact, whatever its kind.
      if (target || topLayer(node) || coversOutside(group)) { return group; }
    }
    return [];
  };

  if (!this || this.nodeType !== 1) {
    return counted(deepest(document, null, innerWidth / 2, innerHeight / 2), null);
  }
  let element = this;
  const rect = Array.from(element.getClientRects()).find((r) => r.width > 0 && r.height > 0);
  if (!rect) { return []; }
  let x = rect.left + rect.width / 2;
  let y = rect.top + rect.height / 2;
  while (element) {
    const layer = layerOver(element, x, y);
    if (layer) { return counted(layer, element); }
    const win = element.ownerDocument.defaultView;
    const frame = win.frameElement;
    if (!frame) { break; }
    const box = frame.getBoundingClientRect();
    const style = win.parent.getComputedStyle(frame);
    x += box.left + frame.clientLeft + parseFloat(style.paddingLeft);
    y += box.top + frame.clientTop + parseFloat(style.paddingTop);
    element = frame;
  }
  return [];
}`

// overlayRefs bounds how many controls of a layer a snapshot names.
const overlayRefs = 10

// overlayGroup names the remote objects one overlay reading creates, so they can be released.
const overlayGroup = "nucleos-overlay"

// underLayer refuses a target whose point is under a layer that does not contain it. It is asked
// before type, select and press with a ref, so before anything is focused or the write window opens.
// A target with no size, a point outside the window or a frame that cannot be located is not
// considered covered.
func (d *Driver) underLayer(ctx context.Context, entry *session, on cdp.SessionID, objectID string, target nodeKey) (*browser.Refusal, error) {
	defer d.hidePanel(ctx, entry)()
	measured, err := d.climb(ctx, entry, on, objectID, func(where aim) bool { return where.Layered })
	// A target that cannot be measured is not considered covered, and the verb then says for itself
	// what is wrong with it. Running out of time is the exception: that is the act's answer.
	if err != nil {
		return nil, ctx.Err()
	}
	if !measured.covered {
		return nil, nil
	}
	d.noteCovered(entry, measured.holder, target)
	return declinedClick(coveredDetail), nil
}

// noteCovered remembers what a covering refusal was about, so the next snapshot can look at what is
// over it even when that is nowhere near the centre of the window. It asks the page nothing: a
// refused act must not look like one on its way to the write window.
func (d *Driver) noteCovered(entry *session, holder, target nodeKey) {
	if holder == (nodeKey{}) {
		holder = target
	}
	d.mu.Lock()
	entry.covered = holder
	d.mu.Unlock()
}

// layerNode is the part of a DOM node that says what a layer contains.
type layerNode struct {
	BackendNodeID   int64       `json:"backendNodeId"`
	FrameID         string      `json:"frameId"`
	Children        []layerNode `json:"children"`
	ShadowRoots     []layerNode `json:"shadowRoots"`
	ContentDocument *layerNode  `json:"contentDocument"`
}

func (d *Driver) describe(ctx context.Context, on cdp.SessionID, objectID string, depth int) (layerNode, error) {
	var payload struct {
		Node layerNode `json:"node"`
	}
	raw, err := d.conn.Call(ctx, on, "DOM.describeNode", map[string]any{
		"objectId": objectID, "depth": depth, "pierce": true,
	})
	if err != nil {
		return payload.Node, err
	}
	err = json.Unmarshal(raw, &payload)
	return payload.Node, err
}

// layerElements runs overlayScript and returns the objects of the elements it found.
func (d *Driver) layerElements(ctx context.Context, on cdp.SessionID, method string, params map[string]any) []string {
	params["objectGroup"] = overlayGroup
	raw, err := d.conn.Call(ctx, on, method, params)
	if err != nil || threw(raw) != nil {
		return nil
	}
	var array struct {
		Result struct {
			ObjectID string `json:"objectId"`
		} `json:"result"`
	}
	if json.Unmarshal(raw, &array) != nil || array.Result.ObjectID == "" {
		return nil
	}
	raw, err = d.conn.Call(ctx, on, "Runtime.getProperties", map[string]any{
		"objectId": array.Result.ObjectID, "ownProperties": true,
	})
	if err != nil {
		return nil
	}
	var properties struct {
		Result []struct {
			Name  string `json:"name"`
			Value struct {
				ObjectID string `json:"objectId"`
			} `json:"value"`
		} `json:"result"`
	}
	if json.Unmarshal(raw, &properties) != nil {
		return nil
	}
	var elements []string
	for _, one := range properties.Result {
		if _, err := strconv.Atoi(one.Name); err == nil && one.Value.ObjectID != "" {
			elements = append(elements, one.Value.ObjectID)
		}
	}
	return elements
}

// coveringLayer is what a layer holds: the nodes of its own process, and the frame targets of the
// other processes it frames. It looks first over what the last covering refusal was about, then at
// the centre of the window. Best effort: a layer that cannot be read is not reported.
func (d *Driver) coveringLayer(ctx context.Context, entry *session) (map[nodeKey]bool, map[cdp.SessionID]bool, bool) {
	d.mu.Lock()
	page, covered := entry.cdp, entry.covered
	d.mu.Unlock()

	on := page
	var elements []string
	if covered.session != "" {
		if objectID, err := d.resolve(ctx, covered); err == nil {
			on = covered.session
			elements = d.layerElements(ctx, on, "Runtime.callFunctionOn", map[string]any{
				"objectId": objectID, "functionDeclaration": overlayScript,
			})
		}
	}
	if len(elements) == 0 {
		on = page
		elements = d.layerElements(ctx, on, "Runtime.evaluate", map[string]any{
			"expression": "(" + overlayScript + ").call(null)",
		})
	}
	if len(elements) == 0 {
		return nil, nil, false
	}
	defer func() {
		_, _ = d.conn.Call(ctx, on, "Runtime.releaseObjectGroup", map[string]any{"objectGroup": overlayGroup})
	}()

	nodes := map[nodeKey]bool{}
	framed := map[string]bool{}
	var walk func(n layerNode)
	walk = func(n layerNode) {
		if n.BackendNodeID != 0 {
			nodes[nodeKey{session: on, backend: n.BackendNodeID}] = true
		}
		if n.FrameID != "" {
			framed[n.FrameID] = true
		}
		for _, child := range slices.Concat(n.Children, n.ShadowRoots) {
			walk(child)
		}
		if n.ContentDocument != nil {
			walk(*n.ContentDocument)
		}
	}
	for _, objectID := range elements {
		if node, err := d.describe(ctx, on, objectID, -1); err == nil {
			walk(node)
		}
	}

	// A frame of another process belongs to the layer when the layer holds it, or holds a frame it
	// is inside.
	sessions := map[cdp.SessionID]bool{}
	d.mu.Lock()
	defer d.mu.Unlock()
	for child := range entry.frames {
		at := child
		for depth := 0; depth < frameDepth; depth++ {
			info, known := entry.frames[at]
			if !known {
				break
			}
			if info.parent == on && framed[info.target] {
				sessions[child] = true
				break
			}
			at = info.parent
		}
	}
	return nodes, sessions, true
}

// overlayOf marks the controls of the covering layer as part of this reading, whatever the budget,
// the cursor, the search or changes-only would have left out, and returns their keys, buttons first.
// The second result is false when there is no covering layer.
func (d *Driver) overlayOf(ctx context.Context, entry *session, collected []found) ([]nodeKey, bool) {
	nodes, sessions, covering := d.coveringLayer(ctx, entry)
	if !covering {
		return nil, false
	}
	var buttons, others []int
	for i, one := range collected {
		if !one.control || one.element.Role == "heading" || (!nodes[one.key] && !sessions[one.key.session]) {
			continue
		}
		if one.element.Role == "button" {
			buttons = append(buttons, i)
		} else {
			others = append(others, i)
		}
	}
	chosen := append(buttons, others...)
	chosen = chosen[:min(len(chosen), overlayRefs)]
	keys := make([]nodeKey, 0, len(chosen))
	for _, i := range chosen {
		collected[i].carried = true
		collected[i].forced = true
		keys = append(keys, collected[i].key)
	}
	return keys, true
}

// overlayFor names the layer's controls by the refs this reading gave them.
func (d *Driver) overlayFor(entry *session, keys []nodeKey) *browser.Overlay {
	d.mu.Lock()
	defer d.mu.Unlock()
	overlay := &browser.Overlay{Refs: make([]string, 0, len(keys))}
	for _, key := range keys {
		if ref, ok := entry.refByNode[key]; ok {
			overlay.Refs = append(overlay.Refs, ref)
		}
	}
	return overlay
}
