package chrome

import (
	"context"
	"encoding/json"
	"sync"
	"time"

	"nucleosbrowser/browser"
	"nucleosbrowser/cdp"
)

// This file is about the load race: `Page.navigate` returns when a navigation is COMMITTED, not
// when the page is there, so a snapshot taken right after would read an empty document on anything
// rendered by script, with no error (an empty reading of a half-loaded page is correct for that
// instant). The answer is not a sleep: watch the page say it is done, with a bound, and SAY SO when
// the bound is reached rather than let silence pass for readiness.

// readyDeadline caps the whole wait. A page not loaded in this long is reported as still loading:
// the agent can act on "not finished" and cannot act on a call that never returns.
const readyDeadline = 15 * time.Second

// idleGrace is how much longer than its load event a page gets to go quiet.
//
// Waiting for network silence alone would hang on anything holding a connection open (a live feed, a
// long poll). Waiting for `load` alone returns before a script-rendered page has any content. So:
// load, then a short while for whatever the scripts started to finish.
const idleGrace = 2 * time.Second

// watcher observes one page target for the two things an act needs to know: whether the document
// changed under it, and whether what replaced it has finished arriving.
type watcher struct {
	mu        sync.Mutex
	navigated bool
	loaded    bool
	idle      bool
	wake      chan struct{}
	cancel    func()
}

// watchPage subscribes before the thing being watched happens.
//
// Before, and not after: a fast page can fire `load` between a navigate call returning and the
// subscription, and a waiter that missed it would report a loaded page as still loading.
func (d *Driver) watchPage(on cdp.SessionID, mainFrame string) *watcher {
	w := &watcher{wake: make(chan struct{}, 1)}
	w.cancel = d.conn.OnEvent(func(event cdp.Event) {
		if event.Session != on {
			return
		}
		switch event.Method {
		case "Page.frameNavigated":
			var params struct {
				Frame struct {
					ID       string `json:"id"`
					ParentID string `json:"parentId"`
				} `json:"frame"`
			}
			if err := json.Unmarshal(event.Params, &params); err != nil {
				return
			}
			// The main frame only. A page that swaps an ad in a subframe has not moved, and an act
			// reported as a navigation would tell the agent to throw away refs that are still good.
			if params.Frame.ParentID != "" || (mainFrame != "" && params.Frame.ID != mainFrame) {
				return
			}
			w.mark(func() {
				w.navigated = true
				w.loaded = false
				w.idle = false
			})
		case "Page.loadEventFired":
			w.mark(func() { w.loaded = true })
		case "Page.lifecycleEvent":
			var params struct {
				FrameID string `json:"frameId"`
				Name    string `json:"name"`
			}
			if err := json.Unmarshal(event.Params, &params); err != nil {
				return
			}
			if mainFrame != "" && params.FrameID != mainFrame {
				return
			}
			switch params.Name {
			case "load":
				w.mark(func() { w.loaded = true })
			case "networkAlmostIdle":
				w.mark(func() { w.idle = true })
			}
		}
	})
	return w
}

func (w *watcher) mark(change func()) {
	w.mu.Lock()
	change()
	w.mu.Unlock()
	select {
	case w.wake <- struct{}{}:
	default:
	}
}

func (w *watcher) stop() {
	if w.cancel != nil {
		w.cancel()
	}
}

// sawNavigation reports whether the document was replaced while this watcher was listening.
func (w *watcher) sawNavigation() bool {
	w.mu.Lock()
	defer w.mu.Unlock()
	return w.navigated
}

// renderGrace is how long a page gets to put a ferried answer on the screen.
//
// Short, because a resolved promise and a DOM write are microtasks. Not zero, because returning
// inside that window hands back the empty shell the ferry exists to prevent.
const renderGrace = 250 * time.Millisecond

// awaitReady waits for the page to finish, and reports whether it gave up waiting.
//
// Only call it when something IS loading (after a navigate, or an act that moved the page): on a
// page that settled long ago it would wait out the deadline and report a finished page as unfinished.
//
// "Finished" includes what the ferry is carrying. A ferried request bypasses the browser's network
// stack, so `networkAlmostIdle` fires while one is still on its way.
func (d *Driver) awaitReady(ctx context.Context, w *watcher, entry *session) (stillLoading bool) {
	overall := time.NewTimer(d.readyWithin)
	defer overall.Stop()
	// Polled as well as woken: the ferry finishing happens on this side, not as a watcher event.
	tick := time.NewTicker(25 * time.Millisecond)
	defer tick.Stop()

	var grace *time.Timer
	var graceC <-chan time.Time
	stopGrace := func() {
		if grace != nil {
			grace.Stop()
			grace, graceC = nil, nil
		}
	}
	defer stopGrace()

	for {
		w.mu.Lock()
		loaded, idle := w.loaded, w.idle
		w.mu.Unlock()
		asked, carrying := d.ferryState(entry)

		switch {
		case carrying > 0 || !(loaded || idle):
			// Something is still on its way. A grace already running predates the page asking for
			// more, and letting it fire would answer about the earlier state.
			stopGrace()
		case idle && asked == 0:
			// The ordinary page: quiet, and it never asked us for anything. Nothing to wait for.
			return false
		case grace == nil:
			// Either it went quiet after a ferried answer — a moment to render it — or it loaded and
			// is still talking to the network, which gets the longer window it always had.
			within := d.idleGrace
			if idle {
				within = renderGrace
			}
			grace = time.NewTimer(within)
			graceC = grace.C
		}

		select {
		case <-w.wake:
		case <-tick.C:
		case <-graceC:
			// Loaded, nothing of ours in flight. Not "still loading": the document is there and the
			// agent can read it. A page that never goes quiet is ordinary.
			return false
		case <-overall.C:
			return true
		case <-ctx.Done():
			return true
		}
	}
}

// ferryState is how much this session has asked the ferry for, and how much is still on its way.
func (d *Driver) ferryState(entry *session) (asked, carrying int) {
	if entry == nil {
		return 0, 0
	}
	d.mu.Lock()
	defer d.mu.Unlock()
	return entry.ferried, entry.carrying
}

// settleGrace is how long an act that ran the page's own code is given to start something.
//
// A REACTION window, not a wait: spent only when the act set nothing in motion; once the page asks
// the ferry for anything, or redraws, the wait switches to that.
const settleGrace = 300 * time.Millisecond

// changeDebounce is how long the page's own observer coalesces before it tells us anything.
//
// A MutationObserver fires per node and this report crosses a socket: undebounced, a page rendering
// a list would send thousands of messages to say one thing.
//
// It is SPENT OUT OF settleGrace, which keeps it short: every millisecond the observer sits on the
// news is a millisecond of the "caused by the act" bound gone before we hear it.
const changeDebounce = 40 * time.Millisecond

// The reaction window is a bound on how late a redraw still counts as CAUSED by the act, and a
// judgement rather than a measurement. A page that renders half a second after a click is read as it
// stood before; the next reading says `still_loading` when it is, and taking another is cheap.

// quietAfterChange is how long a page that redrew has to redraw again before it counts as finished.
//
// Separate from renderGrace: there we KNOW the request completed; here the second half of a
// skeleton-then-data render arrives from a timer we cannot see, and silence is the only evidence.
// A stated bound, not a measurement: a page whose two halves are further apart is read as it stood
// after the first. 500ms covers the ordinary placeholder-then-content gap; longer would be paid by
// every act that redraws once and stops.
const quietAfterChange = 500 * time.Millisecond

// movingBound caps how long a page may hold an act by changing.
//
// A page that never stops changing is ORDINARY (a clock, a carousel, a spinner), and waiting it out
// would cost every act the full deadline. Reaching this bound is not "still loading": the document is
// there and the agent can read it.
const movingBound = 1500 * time.Millisecond

// awaitSettled waits for what an act set in motion WITHOUT replacing the document.
//
// The load race one layer in: on a page that renders itself from an API, a click does not
// navigate, so [Driver.afterAct] would return immediately and the next snapshot would read the page
// before the answer it asked for arrived.
//
// A page that goes on asking is not waited on forever: the overall bound is Open's, and reaching it
// is reported as still loading.
func (d *Driver) awaitSettled(ctx context.Context, entry *session, since time.Time) (stillLoading bool) {
	overall := time.NewTimer(d.readyWithin)
	defer overall.Stop()
	moving := time.NewTimer(d.movingWithin)
	defer moving.Stop()
	// Polled: a ferried request starts and finishes on this side, and a redraw arrives as a binding call.
	tick := time.NewTicker(10 * time.Millisecond)
	defer tick.Stop()

	reactionEnds := time.Now().Add(d.settleWithin)
	started := false

	for {
		_, carrying := d.ferryState(entry)
		changed := d.changedAt(entry)
		// A redraw from before this act is somebody else's news. Only what happened after it began
		// is evidence that it began anything.
		busy := carrying > 0
		drawing := !changed.Before(since) && time.Since(changed) < quietAfterChange
		if busy || drawing {
			started = true
		}

		switch {
		case busy || drawing:
			// Still going. Nothing to decide yet.
		case started:
			// It started something and that something has gone quiet.
			return false
		case time.Now().After(reactionEnds):
			// The act touched the page and the page did nothing: nothing to wait for.
			return false
		}

		// While a request of ours is in flight the moving bound must not fire: it would answer
		// "done" about a page that is mid-request.
		movingC := moving.C
		if busy {
			movingC = nil
		}

		select {
		case <-tick.C:
		case <-movingC:
			// A page that never settles is ordinary, and it is not unfinished — see movingBound.
			return false
		case <-overall.C:
			return true
		case <-ctx.Done():
			return true
		}
	}
}

// noteChange records that a page said it redrew itself.
//
// A timestamp and not a count: the wait needs to know when the changes STOPPED.
func (d *Driver) noteChange(on cdp.SessionID) {
	d.mu.Lock()
	defer d.mu.Unlock()
	owner, known := d.cdpToSession[on]
	if !known {
		return
	}
	if entry, live := d.sessions[owner]; live {
		entry.changedAt = time.Now()
	}
}

// changedAt is when this session's page last said it redrew.
func (d *Driver) changedAt(entry *session) time.Time {
	if entry == nil {
		return time.Time{}
	}
	d.mu.Lock()
	defer d.mu.Unlock()
	return entry.changedAt
}

// mainFrameOf asks which frame is the top one, so the watcher can ignore everything else.
//
// Best effort. An empty answer means the watcher accepts any frame's events: noisier, never wrong in
// the direction that matters.
func (d *Driver) mainFrameOf(ctx context.Context, on cdp.SessionID) string {
	result, err := d.conn.Call(ctx, on, "Page.getFrameTree", nil)
	if err != nil {
		return ""
	}
	var payload struct {
		FrameTree struct {
			Frame struct {
				ID string `json:"id"`
			} `json:"frame"`
		} `json:"frameTree"`
	}
	if err := json.Unmarshal(result, &payload); err != nil {
		return ""
	}
	return payload.FrameTree.Frame.ID
}

// forgetRefs drops every handle a session was holding, because the document they named is gone.
//
// Otherwise an act after a navigation resolves a ref against a document that no longer exists: a CDP
// error the agent reads as a broken browser, or a renderer that reused the number for something
// else. Clearing turns both into "that is not in the current snapshot; take a new one."
//
// lastReported is deliberately KEPT, so the next changes-only read can say everything on the old
// page is gone.
func (d *Driver) forgetRefs(entry *session) {
	d.mu.Lock()
	defer d.mu.Unlock()
	entry.refs = map[string]nodeKey{}
	entry.refByNode = map[nodeKey]string{}
	entry.emitted = map[string]browser.Element{}
	entry.covered = nodeKey{}
	entry.frames = map[cdp.SessionID]frameRef{}
	// What was stopped belonged to the document that is gone. A navigation that came with a response
	// has already emptied the count there; one without (the back-forward cache, about:blank) is
	// emptied here.
	if !entry.countStarted {
		entry.blocked, entry.blockedLast = 0, browser.Refusal{}
	}
	entry.countStarted = false
	entry.ferried = 0
	entry.carrying = 0
	// What is still in flight belongs to the document that is gone; its count-downs must not land
	// on this one. See ferryEpoch.
	entry.ferryEpoch++
	// A question the document that is gone asked is not one this one is asking.
	entry.dialogs = nil
	// A redraw of the document that is gone is not news about the one that replaced it.
	entry.changedAt = time.Time{}
}
