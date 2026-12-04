package chrome

import (
	"context"
	"encoding/json"
	"fmt"
	"sort"

	"nucleosbrowser/cdp"
)

// This file is about one measured fact: the accessibility tree stops at a process boundary.
//
// `Accessibility.getFullAXTree` is asked of a TARGET. A same-process iframe is part of the page's
// tree; a cross-site one is a separate target, and the page's tree holds the <iframe> element and
// nothing inside it. This is the worst failure shape: the reading is CORRECT for the target it was
// taken of, nothing reports a problem, and the agent concludes the form (usually an SSO form) does
// not exist. Connect re-arms auto-attach on every target for the same boundary, for the fence.

// tree is one document, plus the documents framed inside it.
//
// A tree per document rather than one flat node list, because node ids are per document: two
// documents both call their root "1", and merging them would make a walk follow the wrong children.
type tree struct {
	session cdp.SessionID
	nodes   []axNode
	// inner is keyed by the backend node id of the <iframe> element that holds each child, so the
	// walk can splice a framed document in WHERE IT APPEARS; a framed form appended after
	// everything loses which prose belongs to which control.
	inner map[int64]*tree
	// orphans are framed documents whose holder could not be located in this one. Kept and appended
	// rather than dropped: a login form in the wrong place is still the login form.
	orphans []*tree
}

// framed is one child document as this session knows it.
type framed struct {
	session cdp.SessionID
	target  string
}

// frameDepth bounds the descent, so a hostile or broken page that frames pages recursively costs a
// fixed number of round trips. Eight is far past any real login flow.
const frameDepth = 8

// readTree reads the page's accessibility tree and every framed document hanging off it.
func (d *Driver) readTree(ctx context.Context, entry *session) (*tree, error) {
	d.mu.Lock()
	children := map[cdp.SessionID][]framed{}
	for child, info := range entry.frames {
		children[info.parent] = append(children[info.parent], framed{session: child, target: info.target})
	}
	d.mu.Unlock()

	// Ordered, because map iteration is not. Two snapshots of a page that did not move must not
	// differ, or every changes-only read would report the frames as having swapped places.
	for parent := range children {
		siblings := children[parent]
		sort.Slice(siblings, func(i, j int) bool { return siblings[i].target < siblings[j].target })
	}

	root, err := d.readDocument(ctx, entry.cdp)
	if err != nil {
		return nil, err
	}
	d.attachFrames(ctx, root, children, 0)
	return root, nil
}

// attachFrames reads each child document and hangs it off the element that holds it.
func (d *Driver) attachFrames(ctx context.Context, parent *tree, children map[cdp.SessionID][]framed, depth int) {
	if depth >= frameDepth {
		return
	}
	for _, child := range children[parent.session] {
		inner, err := d.readDocument(ctx, child.session)
		if err != nil {
			// A frame that navigated or closed between the attach and this read is not a failed
			// snapshot; one flaky ad frame must not make the page unreadable.
			continue
		}
		d.attachFrames(ctx, inner, children, depth+1)
		if owner, ok := d.frameOwner(ctx, parent.session, child.target); ok {
			parent.inner[owner] = inner
		} else {
			parent.orphans = append(parent.orphans, inner)
		}
	}
}

// readDocument reads one target's accessibility tree.
func (d *Driver) readDocument(ctx context.Context, session cdp.SessionID) (*tree, error) {
	if _, err := d.conn.Call(ctx, session, "Accessibility.enable", nil); err != nil {
		return nil, fmt.Errorf("enabling accessibility: %w", err)
	}
	raw, err := d.conn.Call(ctx, session, "Accessibility.getFullAXTree", nil)
	if err != nil {
		return nil, fmt.Errorf("reading the accessibility tree: %w", err)
	}
	var payload struct {
		Nodes []axNode `json:"nodes"`
	}
	if err := json.Unmarshal(raw, &payload); err != nil {
		return nil, err
	}
	return &tree{session: session, nodes: payload.Nodes, inner: map[int64]*tree{}}, nil
}

// frameOwner finds the <iframe> element in the parent document that holds a framed target.
//
// The target id doubles as the frame id for an out-of-process frame, which is what makes this one
// call rather than a walk of the frame tree. When it does not answer — a renamed method, a frame
// that detached, a nesting this did not follow — the caller keeps the document as an orphan. Losing
// the position is a cost; losing the document is the bug.
func (d *Driver) frameOwner(ctx context.Context, parent cdp.SessionID, frameID string) (int64, bool) {
	if _, err := d.conn.Call(ctx, parent, "DOM.enable", nil); err != nil {
		return 0, false
	}
	result, err := d.conn.Call(ctx, parent, "DOM.getFrameOwner", map[string]any{"frameId": frameID})
	if err != nil {
		return 0, false
	}
	var payload struct {
		BackendNodeID int64 `json:"backendNodeId"`
	}
	if err := json.Unmarshal(result, &payload); err != nil || payload.BackendNodeID == 0 {
		return 0, false
	}
	return payload.BackendNodeID, true
}
