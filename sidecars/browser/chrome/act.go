// §spec pilar-de-browser

package chrome

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"slices"
	"strings"
	"sync/atomic"
	"time"

	"nucleosbrowser/browser"
	"nucleosbrowser/cdp"
)

// Act performs one action against a ref from the last snapshot.
//
// Refusals from the fence are values, not errors (see browser.ActResult). This function returns
// errors only for things that are actually broken; "you may not do that" arrives as a refusal so the
// agent can read it and carry on.
//
// # Why the fence is consulted after the action and not before
//
// The action itself is always allowed: clicking is not what has a consequence, the request the click
// causes is. So Act does the thing, then asks whether the fence stopped anything on the way out, and
// reports that instead of "done".
//
// # The contract is "this act or the next"
//
// A click and the request it causes are not synchronous, so the only thing available is a window,
// and a form submission can miss even a 1.5s one under load. The guarantee is elsewhere: a refusal
// past the window is carried on the session's cursor and listed by the following act as
// `previous-act` (see session.reportedUpTo), without changing its outcome. The agent learns late
// rather than never, and "never" would leave it reasoning about a page that never changed.
func (d *Driver) Act(ctx context.Context, id browser.SessionID, action browser.Action) (browser.ActResult, error) {
	d.gate.RLock()
	defer d.gate.RUnlock()
	defer d.verbRunning()()
	entry, lookupErr := d.lookupAttached(id)
	if lookupErr != nil {
		return browser.ActResult{}, lookupErr
	}

	d.mu.Lock()
	mode := entry.mode
	key, known := entry.refs[action.Ref]
	linked := entry.links[action.Ref]
	pageSession, frameID := entry.cdp, entry.frameID
	asked := entry.answeredTotal
	d.mu.Unlock()

	count := &gestures{}
	ctx, cancel := context.WithTimeout(withGestures(ctx, count), d.actLimit())
	defer cancel()
	// expired is the answer for any browser call of this act that ran out of time: never an error.
	expired := func() bool { return errors.Is(ctx.Err(), context.DeadlineExceeded) }
	timedOut := func(result browser.ActResult) browser.ActResult {
		late := browser.Refused(browser.ConsequenceActTimeout, actTimeoutDetail)
		late.Performed = count.performed()
		late.Navigated, late.URL, late.StillLoading = result.Navigated, result.URL, result.StillLoading
		late.Writes, late.Stopped = result.Writes, result.Stopped
		late.Dialogs = d.answeredSince(entry, asked)
		return late
	}
	// started and gestureAt mark the refusal record; they are taken again just before the verb.
	started := d.refusalCount()
	gestureAt := started
	// early is timedOut for an act that ran out of time before its verb: what was recorded meanwhile
	// goes with the answer.
	early := func() browser.ActResult {
		var result browser.ActResult
		result.Writes = d.drainWrites(entry)
		_, result.Stopped = d.collectBlocks(entry, started, gestureAt, false)
		return timedOut(result)
	}

	// Refused and not queued, and refused from the moment the wheel was ASKED for rather than from
	// the window opening — the two are separated by a process swap, and an act that landed in
	// between would touch a page the person is about to be handed.
	//
	// Second layer: the núcleo refuses this too, from its own record of the session. Neither is
	// redundant: this one holds even if the núcleo's row and the browser disagree about who is
	// driving, as after a crash between the two.
	if d.personHolds(id) {
		return browser.Refused(
			browser.ConsequencePersonDriving,
			"a person is driving this session; the agent has no wheel until they hand it back",
		), nil
	}
	if mode != browser.ModeAgent {
		return browser.Refused(
			browser.ConsequenceWheelRequested,
			"the wheel has been asked for; this session is the person's now",
		), nil
	}

	// An owner tab never takes a file: the agent's disk is not the owner's page's business.
	if refusal := d.ownerRefusal(action.Kind); refusal != nil {
		return declinedBy(refusal), nil
	}

	if needsRef(action.Kind) && action.Ref == "" {
		return browser.Refused(
			browser.ConsequenceNotApplicable,
			fmt.Sprintf("%q has to name something the last snapshot showed", action.Kind),
		), nil
	}

	// A ref is resolved when one was given; back and goto name no element, a page scroll moves what
	// is not in a snapshot yet, and a key goes wherever focus already is. `needsRef` is the list.
	var objectID string
	if action.Ref != "" {
		if !known {
			// Not an error: the agent named something no snapshot showed it, so it comes back as a
			// refusal it can act on, most often by taking a fresh snapshot.
			return browser.Refused(
				browser.ConsequenceStaleRef,
				fmt.Sprintf("ref %q is not in the current snapshot; take a new one", action.Ref),
			), nil
		}
		resolved, err := d.resolve(ctx, key)
		if err == nil {
			err = d.stillConnected(ctx, key.session, resolved)
		}
		switch {
		case expired():
			return early(), nil
		case errors.Is(err, errNodeGone):
			return browser.Refused(
				browser.ConsequenceStaleRef,
				fmt.Sprintf("ref %q is no longer on the page; take a new snapshot", action.Ref),
			), nil
		case err != nil:
			return browser.ActResult{}, err
		}
		objectID = resolved
	}

	// The panel is the person's. A ref that is one of its nodes is refused here, before it can be
	// focused. Where a key or text LANDS is decided later, by press and typeInto themselves, after
	// their focus step: see panelFocusGuard.
	if action.Ref != "" {
		if refusal := d.panelNodeGuard(ctx, entry, action.Kind, pageSession, key); refusal != nil {
			if expired() {
				return early(), nil
			}
			return declinedBy(refusal), nil
		}
	}

	// Both asked before anything touches the page and before the write window can open.
	if action.Ref != "" {
		refusal, err := d.unchanged(ctx, entry, key, action.Ref)
		if refusal == nil && err == nil && takesInput(action.Kind) {
			var answer string
			answer, err = d.callOnValue(ctx, key.session, objectID, disabledQuestion, "")
			if answer == "disabled" {
				refusal = disabledRefusal()
			}
		}
		switch {
		case expired():
			return early(), nil
		case err != nil:
			return browser.ActResult{}, err
		case refusal != nil:
			// Behind a modal dialog the page is inert and can be missing from the accessibility tree,
			// which reads as a stale ref. The layer is the truer answer, and it refuses just the same.
			if refusal.Consequence == browser.ConsequenceStaleRef &&
				(action.Kind == browser.ActionClick || underLayers(action.Kind)) {
				covered, err := d.underLayer(ctx, entry, key.session, objectID, key)
				switch {
				case expired():
					return early(), nil
				case err != nil:
					return browser.ActResult{}, err
				case covered != nil:
					refusal = covered
				}
			}
			return declinedBy(refusal), nil
		}
	}

	// Where the act lands. An element carries its own document with it, because a cross-site frame
	// is a separate target and a key dispatched at the page would arrive in the wrong one.
	on := pageSession
	if action.Ref != "" {
		on = key.session
	}

	// A click looks for itself, at the point it is about to press. These three would reach the node
	// through anything, so a layer over it is asked about before it is focused.
	if action.Ref != "" && underLayers(action.Kind) {
		refusal, err := d.underLayer(ctx, entry, on, objectID, key)
		switch {
		case expired():
			return early(), nil
		case err != nil:
			return browser.ActResult{}, err
		case refusal != nil:
			return declinedBy(refusal), nil
		}
	}

	// What is stopped from here on happened during this act, and from the first gesture on it can
	// have been caused by it (see collectBlocks).
	started = d.refusalCount()
	gestureAt = started
	var firstGesture atomic.Int64
	firstGesture.Store(-1)
	count.begin = func() {
		gestureAt = d.refusalCount()
		firstGesture.Store(int64(gestureAt))
	}

	// Watched from before the action: a click and the navigation it causes are not synchronous
	// either.
	moved := d.watchPage(pageSession, frameID)
	defer moved.stop()
	// Stamped before the act, because the wait afterwards has to tell what this act caused from
	// what the page was already doing.
	began := time.Now()

	// The write window (see chrome/write.go). Armed before the verb and shut when this function
	// returns, so "this act caused it" is literal rather than a guessed duration. The defer covers
	// every path out, including a declining verb: a window left open would be a permission
	// outliving the act it belonged to.
	// Click and press open it themselves, after their last refusal test.
	arm := func() {
		if opensAForm(action.Kind) {
			d.armWrite(ctx, entry, on, objectID, action)
		}
	}
	defer d.disarmWrite(entry)

	// The verb has a context of its own, so it can be given up on while the act goes on (see
	// giveUpOnStall).
	verb, abandon := context.WithCancel(ctx)
	defer abandon()
	var stalled atomic.Bool
	finished := make(chan struct{})
	switch action.Kind {
	case browser.ActionClick, browser.ActionPress, browser.ActionType, browser.ActionSelect:
		go d.giveUpOnStall(id, &firstGesture, finished, func() {
			stalled.Store(true)
			abandon()
		})
	}

	var refusal *browser.Refusal
	var matches *bool
	var err error
	switch action.Kind {
	case browser.ActionClick:
		refusal, err = d.click(verb, entry, on, objectID, key, arm)
	case browser.ActionScroll:
		if objectID == "" {
			refusal, err = d.scrollPage(verb, on, action.Text)
		} else {
			err = d.callOnGesture(verb, on, objectID, "function() { this.scrollIntoView({block: 'center'}); }")
		}
	case browser.ActionType:
		refusal, matches, err = d.typeInto(verb, entry, on, objectID, action.Text)
	case browser.ActionSelect:
		refusal, matches, err = d.choose(verb, on, objectID, action.Text)
	case browser.ActionUpload:
		refusal, err = d.attach(verb, entry, on, objectID, action)
	case browser.ActionPress:
		refusal, err = d.press(verb, entry, on, objectID, action.Text, arm)
	case browser.ActionBack:
		refusal, err = d.goBack(verb, entry)
	case browser.ActionGoto:
		refusal, err = d.goTo(verb, entry, action.Text)
	default:
		unknown := browser.Refused(
			browser.ConsequenceNotApplicable,
			fmt.Sprintf("unknown action kind %q", action.Kind),
		)
		unknown.Refusal.Next = browser.NextNone
		return unknown, nil
	}
	close(finished)
	// Once given up on, what the verb says is about its cancelled calls and not about the page.
	// A block that counts and was already observed prevails over the verb's error.
	if err != nil && !expired() && !stalled.Load() {
		if seen, _ := d.newRefusal(id, gestureAt); seen == nil {
			return browser.ActResult{}, err
		}
	}
	if refusal != nil && !expired() && !stalled.Load() {
		// Still through afterAct: a page can have moved for its own reasons while the act was in
		// flight, and the agent's refs are stale either way.
		declined := declinedBy(refusal)
		declined.Performed = count.performed()
		declined = d.afterAct(ctx, entry, moved, false, began, declined)
		// Drained here too: a session carries writes that landed after the PREVIOUS act's window
		// closed, and dropping them here would lose a record on the one path where nothing else
		// reports anything.
		declined.Writes = d.drainWrites(entry)
		declined.Dialogs = d.answeredSince(entry, asked)
		// The verb's own refusal stands; what was stopped meanwhile is only listed.
		_, declined.Stopped = d.collectBlocks(entry, started, gestureAt, false)
		return declined, nil
	}

	// Waits for the fence to have its say. Only a block that counts ends the wait early.
	d.refusalFor(ctx, id, gestureAt)

	result := browser.Done()
	result.Performed = count.performed()
	result = d.afterAct(ctx, entry, moved, ranPageCode(action.Kind), began, result)
	// Read once, after the last wait. With the deadline passed this still reports a block already
	// observed, which prevails. An act can be refused AND move the page, and both are reported.
	refused, stopped := d.collectBlocks(entry, started, gestureAt, true)
	if refused != nil {
		blocked := browser.Refused(refused.Consequence, blockDetail(refused.Consequence, refused.Detail)+observedDuringAct)
		blocked.Refusal.Origin = refused.Origin
		if refused.Consequence == browser.ConsequenceNewTarget && linked {
			blocked.Refusal.Next = browser.NextGoto
			blocked.Refusal.Detail += linkWindowAdvice
		}
		result.Outcome, result.Refusal = blocked.Outcome, blocked.Refusal
	}
	result.Stopped = stopped
	// After afterAct and never before it. A form submission IS a navigation, so the record of it is
	// written while the wait for the new document is still running; draining first would hand the
	// write to whatever act came next.
	result.Writes = d.drainWrites(entry)
	if refused == nil && expired() {
		return timedOut(result), nil
	}
	if refused == nil {
		result.FieldMatches = matches
	}
	result.Dialogs = d.answeredSince(entry, asked)
	return result, nil
}

// linkWindowAdvice is added to a link's new-target refusal. The URL is not repeated: the page wrote
// it.
const linkWindowAdvice = "; use goto with the URL shown for this link in the snapshot"

// windowStallGrace is how long a verb may go on once its gesture has tried to open a window.
const windowStallGrace = 2 * time.Second

// giveUpOnStall abandons a verb still unfinished windowStallGrace after its gesture tried to open a
// window. Closing that window while it is paused can leave the gesture that opened it unanswered for
// good (the opener shares its renderer), and the answer is already known: new-target.
func (d *Driver) giveUpOnStall(id browser.SessionID, firstGesture *atomic.Int64, finished <-chan struct{}, give func()) {
	tick := time.NewTicker(50 * time.Millisecond)
	defer tick.Stop()
	for {
		select {
		case <-finished:
			return
		case <-tick.C:
		}
		if since := int(firstGesture.Load()); since >= 0 && d.windowBlocked(id, since) {
			break
		}
	}
	select {
	case <-finished:
	case <-time.After(windowStallGrace):
		give()
	}
}

// windowBlocked reports a new window stopped after since, of this session or of no session.
func (d *Driver) windowBlocked(id browser.SessionID, since int) bool {
	d.mu.Lock()
	defer d.mu.Unlock()
	return slices.ContainsFunc(d.counted, func(block blockRecord) bool {
		return block.Seq > since && block.Consequence == browser.ConsequenceNewTarget &&
			(block.Session == id || block.Session == "")
	})
}

// declinedBy turns a verb's own refusal into a result, keeping the next step it named.
func declinedBy(refusal *browser.Refusal) browser.ActResult {
	result := browser.Refused(refusal.Consequence, refusal.Detail)
	if refusal.Next != "" {
		result.Refusal.Next = refusal.Next
	}
	return result
}

// errNodeGone says the node behind a ref has left the page.
var errNodeGone = errors.New("chrome: the node behind the ref is gone")

// stillConnected refuses a node that was removed from the document and not yet collected: it still
// resolves, and every geometry question about it answers as if it were merely invisible.
func (d *Driver) stillConnected(ctx context.Context, on cdp.SessionID, objectID string) error {
	answer, err := d.callOnValue(ctx, on, objectID,
		"function() { return this.isConnected === false ? 'detached' : 'connected'; }", "")
	if err != nil {
		return err
	}
	if answer == "detached" {
		return errNodeGone
	}
	return nil
}

// opensAForm says which verbs may arm the write window.
//
// Click and press, and nothing else. Type, select and upload change what a form CARRIES and do not
// send it; scroll, back and goto are not acts on a control at all. The window is a permission, and
// one a verb opens by accident is one nobody granted.
//
// Do not add upload: the file goes when the form is submitted, by a later click, and that click
// opens the window that judges it.
func opensAForm(kind browser.ActionKind) bool {
	return kind == browser.ActionClick || kind == browser.ActionPress
}

// ranPageCode says whether this verb handed control to the page's own scripts.
//
// Scroll is in the list: "it moves the viewport and runs no handler" is false on any page with an
// infinite list, where scrolling is THE gesture that loads more.
//
// Back and goto are not here because they navigate, and a navigation is the other branch of
// afterAct — which waits on the load rather than on a reaction.
func ranPageCode(kind browser.ActionKind) bool {
	switch kind {
	case browser.ActionClick, browser.ActionType, browser.ActionSelect,
		browser.ActionPress, browser.ActionScroll, browser.ActionUpload:
		return true
	default:
		return false
	}
}

// underLayers says which verbs refuse a ref under a layer before doing anything. Upload is not one:
// a file input is commonly hidden behind a drawn button.
func underLayers(kind browser.ActionKind) bool {
	switch kind {
	case browser.ActionType, browser.ActionSelect, browser.ActionPress:
		return true
	default:
		return false
	}
}

// needsRef says which verbs have to name an element. The other three act on the page, on the
// history, or on whatever has focus; requiring a ref for scroll would make content not yet in a
// snapshot unreachable.
func needsRef(kind browser.ActionKind) bool {
	switch kind {
	case browser.ActionClick, browser.ActionType, browser.ActionSelect, browser.ActionUpload:
		return true
	default:
		return false
	}
}

// afterAct says what the act did to the page, when it did anything.
//
// Two ways a page can change under an act. A navigation replaces the document, handled below. An
// act that runs the page's own code and does NOT navigate is the SPA case (the click that fetches
// and re-renders), which must not return before the page has anything to show. See
// [Driver.awaitSettled]: a short reaction window that costs nothing when nothing started, and
// turns into a real wait when something did.
func (d *Driver) afterAct(ctx context.Context, entry *session, moved *watcher, ranCode bool, began time.Time, result browser.ActResult) browser.ActResult {
	if !moved.sawNavigation() {
		if ranCode {
			result.StillLoading = d.awaitSettled(ctx, entry, began)
		}
		return result
	}
	result.Navigated = true
	result.StillLoading = d.awaitReady(ctx, moved, entry)
	d.forgetRefs(entry)
	d.readTargetInfo(ctx, entry)
	d.mu.Lock()
	result.URL = entry.final
	d.mu.Unlock()
	return result
}

func (d *Driver) resolve(ctx context.Context, key nodeKey) (string, error) {
	result, err := d.conn.Call(ctx, key.session, "DOM.resolveNode", map[string]any{
		"backendNodeId": key.backend,
	})
	var protocol *cdp.ProtocolError
	if errors.As(err, &protocol) && strings.Contains(protocol.Message, "No node with given id") {
		return "", errNodeGone
	}
	if err != nil {
		return "", fmt.Errorf("resolving the node behind the ref: %w", err)
	}
	var payload struct {
		Object struct {
			ObjectID string `json:"objectId"`
		} `json:"object"`
	}
	if err := json.Unmarshal(result, &payload); err != nil {
		return "", err
	}
	if payload.Object.ObjectID == "" {
		return "", errNodeGone
	}
	return payload.Object.ObjectID, nil
}

// errPageThrew is a page script that threw inside a call of ours. The exception is not carried: it is
// the page's text.
var errPageThrew = errors.New("chrome: the page threw while the browser was acting on it")

// threw reads a Runtime answer for an exception, which arrives as a successful call.
func threw(result json.RawMessage) error {
	var payload struct {
		ExceptionDetails json.RawMessage `json:"exceptionDetails"`
	}
	if err := json.Unmarshal(result, &payload); err != nil {
		return err
	}
	if len(payload.ExceptionDetails) > 0 && string(payload.ExceptionDetails) != "null" {
		return errPageThrew
	}
	return nil
}

func callOnParams(objectID, function string) map[string]any {
	return map[string]any{
		"objectId":            objectID,
		"functionDeclaration": function,
		"awaitPromise":        true,
	}
}

func (d *Driver) callOn(ctx context.Context, on cdp.SessionID, objectID, function string) error {
	result, err := d.conn.Call(ctx, on, "Runtime.callFunctionOn", callOnParams(objectID, function))
	if err != nil {
		return err
	}
	return threw(result)
}

// callOnGesture is callOn for a function that is itself the act.
func (d *Driver) callOnGesture(ctx context.Context, on cdp.SessionID, objectID, function string) error {
	result, err := d.gesture(ctx, on, "Runtime.callFunctionOn", callOnParams(objectID, function))
	if err != nil {
		return err
	}
	return threw(result)
}
