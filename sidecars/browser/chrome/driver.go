// §spec pilar-de-browser

// Package chrome implements browser.Driver over CDP.
//
// # The fence is a constructor, not a flag
//
// "If the interceptor is not attached, the tab does not navigate." The strongest way to say that in
// Go is to make an unfenced Driver impossible to hold. [Connect] attaches the interception and
// returns an error if it cannot; there is no exported way to build a Driver otherwise. So there is
// no `if !d.fenced` to forget, and no window between construction and arming.
//
// The interception goes on the BROWSER session (see cdp.SessionID): a page-session fence never sees
// a service worker's script fetch at all.
//
// The policy the fence enforces lives in the fence package, pure and table-tested. This package is
// the wiring: it decides nothing, and every rule it applies comes from there.
package chrome

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"slices"
	"sync"
	"sync/atomic"
	"time"

	"nucleosbrowser/browser"
	"nucleosbrowser/cdp"
	"nucleosbrowser/fence"
)

// Driver drives one browser. Holding one means the fence is attached.
type Driver struct {
	conn   *cdp.Conn
	policy fence.Policy
	// actWithin is the deadline of one act; zero means actDeadline. Only tests shorten it.
	actWithin time.Duration

	mu       sync.Mutex
	sessions map[browser.SessionID]*session
	counter  int
	// targets maps a CDP target to the session that owns it, so a popup can be traced back to the
	// session whose page opened it.
	targets map[string]browser.SessionID
	// cdpToSession maps an attached CDP session to ours, so a refusal raised by the fence can be
	// reported against the act that caused it. Not every CDP session has an entry: a block with
	// none belongs to no session (see record).
	cdpToSession map[cdp.SessionID]browser.SessionID
	// contexts is where each of a page's worlds is, by the origin Chromium reports for it. The
	// ferry's same-origin rule reads it from here and never from the page — a restriction the
	// restricted thing gets to describe is not one.
	contexts map[contextKey]executionContext
	// casts are the live screencasts, by the page session they run on, guarded by mu. castCtl
	// serialises starting and stopping them, so a stop that follows the last viewer leaving cannot
	// land on the stream a new viewer has just started.
	casts   map[cdp.SessionID]*screencast
	castCtl sync.Mutex

	counted  []blockRecord
	noise    []blockRecord
	blockSeq int

	// gate is what makes the person's turn a swap and not a race. Every exported agent verb holds it
	// for READING for as long as it runs; BeginPerson and EndPerson hold it for WRITING, so a verb in
	// flight finishes first and none starts in the middle of the swap. Taken at exported entry points
	// only, and no exported method calls another, so it never recurses under a waiting writer.
	gate sync.RWMutex
	// person is the person's turn, or nil. Read without a lock by the fence, which answers requests
	// from goroutines that must never wait on the gate: a paused request nobody answers wedges the
	// renderer the swap itself is waiting on.
	person atomic.Pointer[personState]
	// personBegun is set by BeginPerson inside the same d.mu critical section as its sole-session
	// check, and Open refuses to insert a session while it is set. Guarded by mu. Unlike person it is
	// true from the moment the fence is about to lift, so an Open that is mid-flight cannot slip in.
	personBegun bool

	// visible marks a driver whose browser has a window a person looks at (the panel). personSwitch is
	// the proxy's person switch, moved by BeginPerson/EndPerson; personTargets are the popups the
	// person opened, by target id, closed by EndPerson. All three are set by MakeVisible before any
	// Open, personTargets guarded by mu.
	visible       bool
	personSwitch  func(bool)
	personTargets map[string]cdp.SessionID

	// swept closes when the profile has been cleared of service workers, and sweepErr says whether
	// that succeeded. Open waits on it — see waitForSweep. sweepErr is written before the close and
	// read only after it, which is what makes it safe without a lock.
	swept chan struct{}
	// tabs waits for the browser's own window and checks a new page came alive. See tabWatch.
	tabs     *tabWatch
	sweepErr error

	// How long a page is given to arrive, and how long after its load event it is given to go
	// quiet. Fields rather than constants so a test can shorten them.
	readyWithin time.Duration
	idleGrace   time.Duration
	// settleWithin is how long an act that did not navigate waits to see whether it started
	// anything. Paid once per such act, so tests shorten it.
	settleWithin time.Duration
	// movingWithin caps how long a page may hold that wait by redrawing. See movingBound.
	movingWithin time.Duration
	// promptTimeout is how long a prompt put to a person waits before it is cancelled.
	promptTimeout time.Duration

	// embedded marks a driver attached to a browser that is not ours (the person's WebView2): it never
	// creates a target, so Open is refused and the profile sweep, which needs a scratch page, is
	// skipped. See ConnectEmbedded.
	embedded bool
	// onGone is told which session's tab the person closed (embedded only), guarded by mu.
	onGone func(browser.SessionID)
	// owner is set on a driver that works in a tab of the OWNER's browser (see ConnectOwner), and
	// nil on every other driver. It is read-only after construction.
	owner *ownerState

	// What tells a window the driver made from one a page made, guarded by mu. firstPage is the first
	// page that reported its state, which is the browser's startup page; askedForPage is set when the
	// first Target.createTarget is about to be sent; creating holds the creations still unanswered
	// (each closes its channel when answered) and created the targets they returned.
	firstPage    string
	askedForPage bool
	creating     map[chan struct{}]bool
	created      map[string]bool
	// announced is the windows Page.windowOpen already recorded, so their attach is not recorded
	// again. Guarded by mu.
	announced []announcedWindow
}

type announcedWindow struct {
	owner browser.SessionID
	at    time.Time
}

// windowPairing is how long after Page.windowOpen an attach is still taken to be that same window.
const windowPairing = 2 * time.Second

type session struct {
	id        browser.SessionID
	target    string
	cdp       cdp.SessionID
	mode      browser.Mode
	requested string
	final     string
	title     string
	// frameID is this target's top frame, kept so a wait for "the page is ready" can ignore the
	// lifecycle of every subframe. A page whose advertisement finished loading has not finished.
	frameID string
	// changedAt is when the page last told us it redrew itself, which is the only signal there is
	// for an act that changes a page without asking us for anything — a menu opening, a route
	// rendering from data already in memory, a list filtering itself.
	changedAt time.Time
	// reportedUpTo is how far into the refusal record this session has already been told, so a
	// refusal that lands after an act's settle window arrives on the NEXT act instead of being lost.
	reportedUpTo int
	// refs maps a snapshot ref ("e5") to the node it named. The agent may only act on something a
	// snapshot actually showed it — see Act.
	refs map[string]nodeKey
	// links says which of those refs were links whose URL the snapshot showed, so a refused new window
	// can say the agent may simply go there.
	links map[string]bool
	// answered is the latest dialogs and answeredTotal how many there have been, for the act that
	// provoked them. Neither is reset with the document.
	answered      []browser.Dialog
	answeredTotal int
	// refByNode is what makes a ref MEAN the same thing twice. Keying on the backend node id, which
	// Chromium keeps stable for the life of the node, makes a ref a handle on an ELEMENT rather than
	// on a position: minted by position, a snapshot after a click would renumber the page.
	refByNode map[nodeKey]string
	// frames are the documents Chromium decided to run in their own processes, and the session each
	// one is framed by. A cross-site iframe is a separate target with a separate accessibility tree,
	// so without this the snapshot stops at the process boundary — see Snapshot.
	frames map[cdp.SessionID]frameRef
	// mintedRefs counts how many have ever been handed out for this session, so a ref is never
	// reused for a different node after the first one leaves the page.
	mintedRefs int
	// lastReported is every control of the previous snapshot by ref, carried or cut, kept so the next
	// one can say what left the page.
	lastReported map[string]browser.Element
	// emitted is what the agent was actually SHOWN under each ref, which is what a changes-only read
	// compares against and what an act checks the node still is.
	emitted map[string]browser.Element
	// covered is what the last covering refusal in this document was about. Zero when there was none.
	covered nodeKey
	// blocked counts what the injected CSP stopped in THIS document, and blockedLast is the most
	// recent one. Per document, and reset when it changes: the count answers "is what I am reading
	// the whole page".
	blocked     int
	blockedLast browser.Refusal
	// countStarted says the response of a new document already emptied the count, so forgetting that
	// navigation's refs must not empty what the new document has had stopped since.
	countStarted bool
	// ferried counts the requests this document has asked us to carry, so a page that polls cannot
	// have us carrying its traffic forever. carrying is how many are in flight right now, which is
	// what a wait for "the page is ready" has to include: a ferried request does not go through the
	// browser's network stack, so `networkAlmostIdle` fires while it is still on its way.
	ferried  int
	carrying int
	// ferryEpoch names the document carrying counts against. forgetRefs zeroes carrying when the
	// document changes while requests the old one asked for are still on their way; each of those
	// counts itself down only if the epoch it counted up in is still current, or the count would go
	// negative and a later page would be reported ready while its own requests were in flight.
	ferryEpoch int
	// dialogs are the questions THIS document put to a person and the answers it was given in their
	// place. Per document and reset with the rest.
	dialogs []browser.Dialog
	// status is the HTTP status of the last main-frame document response, or 0 for a page that never
	// produced one. See recordStatus for why it is not reset with the rest of this struct.
	status int
	// mayWrite is the write window one act opens: the permission for a single form submission, for
	// as long as that act lasts. Nil the rest of the time, which is the ordinary state — see
	// chrome/write.go for why the lifetime is the act's and not a number of milliseconds.
	mayWrite *writeWindow
	// attachDir is where this session's uploads were written, or empty until one is. Per session
	// and not per act, because Chromium reads a file input's file when the FORM IS SUBMITTED, a
	// later act than the one that attached it. Removed by Close.
	attachDir string
	// writes are the form submissions this session has actually sent and not yet reported. NOT reset
	// with the rest of the per-document state: a submission navigates, so resetting on navigation
	// would throw away the record of the very thing that caused it.
	writes []browser.Write
	// panel is what a visible session keeps for its panel, or nil for a session without one.
	panel *panelState
	// detached is set while the CDP session is let go of (embedded driver only); guarded by Driver.mu.
	detached bool
	// chain is main-frame Document requests made while detached; nil otherwise. Guarded by Driver.mu.
	chain *chainRecorder
}

// contextKey names one execution context. The id is unique within a target and not across them, so
// the session is part of the key.
type contextKey struct {
	session cdp.SessionID
	id      int64
}

// nodeKey identifies a node across every document a session can see.
//
// The backend node id alone is not enough: it is minted by a RENDERER, and a cross-site frame is a
// different renderer, so two documents in one session can hand out the same number for two
// unrelated elements. Keying on the session as well keeps a ref a handle on one element.
type nodeKey struct {
	session cdp.SessionID
	backend int64
}

// frameRef is a document in its own process: its target id, and the session that frames it.
//
// Parent is recorded rather than assumed to be the page, because frames nest. It is read off the
// session the attach arrived ON, which is the only place the relationship is stated.
type frameRef struct {
	target string
	parent cdp.SessionID
}

// Connect attaches the fence and returns a Driver.
//
// The order below is the security argument, and a test asserts it: the policy is checked before a
// single call goes out, interception is armed before auto-attach, and no target is created by this
// function at all.
func Connect(ctx context.Context, conn *cdp.Conn, policy fence.Policy) (*Driver, error) {
	// First, and before touching the browser. Do not "fix" a missing policy with a default: the
	// default would be the permissive one.
	if err := policy.Validate(); err != nil {
		return nil, fmt.Errorf("%w: %v", browser.ErrFenceNotAttached, err)
	}

	// Listening BEFORE discovery and auto-attach: a startup window that is already there reports while
	// they are armed, and a report nobody hears costs the first tab the whole startupWindowWait.
	tabs := newTabWatch()
	unwatch := conn.OnEvent(tabs.observe)

	if err := armBrowserFence(ctx, conn, true); err != nil {
		unwatch()
		return nil, err
	}

	driver := newDriverWatching(conn, policy, tabs)
	driver.startSweep()
	return driver, nil
}

// armBrowserFence puts the interception, optionally the browser-level auto-attach, and the download
// denial on the browser session. Every failure is ErrFenceNotAttached.
func armBrowserFence(ctx context.Context, conn *cdp.Conn, autoAttach bool) error {
	if _, err := conn.Call(ctx, cdp.BrowserSession, "Fetch.enable", map[string]any{
		"patterns":           []map[string]any{{"urlPattern": "*"}},
		"handleAuthRequests": true,
	}); err != nil {
		return fmt.Errorf("%w: %v", browser.ErrFenceNotAttached, err)
	}

	if autoAttach {
		// Discovery is what makes the browser say when a page has come alive (targetInfoChanged), which
		// createPage waits on. Best effort: without it a page is made after the wait times out.
		_, _ = conn.Call(ctx, cdp.BrowserSession, "Target.setDiscoverTargets", map[string]any{"discover": true})
		// waitForDebuggerOnStart closes the TOCTOU window: a new target is born paused, with an empty
		// url, and the interception is already on before it may navigate.
		if _, err := conn.Call(ctx, cdp.BrowserSession, "Target.setAutoAttach", map[string]any{
			"autoAttach":             true,
			"waitForDebuggerOnStart": true,
			"flatten":                true,
		}); err != nil {
			return fmt.Errorf("%w: %v", browser.ErrFenceNotAttached, err)
		}
	}

	// Downloads. Fatal rather than best-effort, deliberately: the response-stage Content-Disposition
	// check would still catch most of them, so refusing to start costs availability on a Chrome that
	// renamed this method, but a fence that is not fully there must not look like one.
	//
	// The events are how a download denied here alone (a[download], a blob:) is reported.
	if _, err := conn.Call(ctx, cdp.BrowserSession, "Browser.setDownloadBehavior", map[string]any{
		"behavior":      "deny",
		"eventsEnabled": true,
	}); err != nil {
		return fmt.Errorf("%w: downloads not denied: %v", browser.ErrFenceNotAttached, err)
	}
	return nil
}

// newDriver builds the Driver and subscribes it to the connection. It arms nothing: Connect and
// ConnectEmbedded each arm the fence first and only then call it, so a Driver still cannot exist
// without one.
func newDriver(conn *cdp.Conn, policy fence.Policy) *Driver {
	tabs := newTabWatch()
	conn.OnEvent(tabs.observe)
	return newDriverWatching(conn, policy, tabs)
}

// newDriverWatching is newDriver for a caller that already has tabs subscribed to the connection.
func newDriverWatching(conn *cdp.Conn, policy fence.Policy, tabs *tabWatch) *Driver {
	driver := &Driver{
		conn:         conn,
		policy:       policy,
		sessions:     map[browser.SessionID]*session{},
		targets:      map[string]browser.SessionID{},
		cdpToSession: map[cdp.SessionID]browser.SessionID{},
		contexts:     map[contextKey]executionContext{},
		casts:        map[cdp.SessionID]*screencast{},
		creating:     map[chan struct{}]bool{},
		created:      map[string]bool{},
		swept:        make(chan struct{}),
		tabs:         tabs,
		readyWithin:  readyDeadline,
		idleGrace:    idleGrace,
		settleWithin: settleGrace,
		movingWithin: movingBound,

		promptTimeout: promptTimeoutDefault,
	}
	conn.OnEvent(driver.onEvent)
	conn.OnEvent(driver.onFetchPaused)
	conn.OnEvent(driver.onAuthRequired)
	conn.OnEvent(driver.onLogEntry)
	conn.OnEvent(driver.onRuntimeEvent)
	// Subscribed here, with the others, and not when a page opens: a dialog that arrives with nobody
	// listening leaves the renderer frozen for the life of the session.
	conn.OnEvent(driver.onDialog)
	conn.OnEvent(driver.onScreencastFrame)
	conn.OnEvent(driver.onFileChooser)
	conn.OnEvent(driver.onDownload)
	conn.OnEvent(driver.onFrameTree)
	conn.OnEvent(driver.onPanelEvent)
	return driver
}

func (d *Driver) Name() string { return "chrome" }

// Policy returns the fence this driver enforces, for a health readout to show.
func (d *Driver) Policy() fence.Policy { return d.policy }

// onEvent services targets that are born paused.
//
// Auto-attach is HIERARCHICAL: a browser-level subscription is offered pages, but a page's own
// out-of-process iframes are only offered to whoever auto-attached on THAT page's session, so every
// attached target re-arms before it is released.
func (d *Driver) onEvent(event cdp.Event) {
	if event.Method == "Target.detachedFromTarget" {
		d.onDetached(event)
		return
	}
	switch event.Method {
	case "Page.windowOpen":
		d.onWindowOpen(event)
		return
	case "Target.targetInfoChanged":
		d.noteFirstPage(event)
		return
	}
	if event.Method != "Target.attachedToTarget" {
		return
	}
	var params struct {
		SessionID  cdp.SessionID `json:"sessionId"`
		TargetInfo struct {
			TargetID string `json:"targetId"`
			Type     string `json:"type"`
			OpenerID string `json:"openerId"`
			URL      string `json:"url"`
			Subtype  string `json:"subtype"`
		} `json:"targetInfo"`
		WaitingForDebugger bool `json:"waitingForDebugger"`
	}
	if err := json.Unmarshal(event.Params, &params); err != nil {
		return
	}

	// A page with no opener is judged here, on arrival and before any call: what the driver had asked
	// for at this moment is what decides it. A prerender is a page target and not a window.
	ours, pending := true, []chan struct{}(nil)
	if params.TargetInfo.Type == "page" && params.TargetInfo.OpenerID == "" &&
		params.TargetInfo.Subtype == "" && !d.embedded {
		ours, pending = d.judgePage(params.TargetInfo.TargetID)
	}

	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()

	// Re-arm on this target's own children before letting it run.
	_, _ = d.conn.Call(ctx, params.SessionID, "Target.setAutoAttach", map[string]any{
		"autoAttach":             true,
		"waitForDebuggerOnStart": true,
		"flatten":                true,
		"filter":                 []map[string]any{{}},
	})

	// A popup belongs to the session whose page opened it. Identified by openerId and never by
	// arrival order: Chrome can raise three page attaches for one window.open, and a "first new
	// target" heuristic binds the fence to the wrong one, silently.
	owner := browser.SessionID("")
	if params.TargetInfo.OpenerID != "" {
		d.mu.Lock()
		if known, ok := d.targets[params.TargetInfo.OpenerID]; ok {
			owner = known
			d.targets[params.TargetInfo.TargetID] = known
			d.cdpToSession[params.SessionID] = known
		}
		d.mu.Unlock()
	}

	// A frame Chromium chose to run somewhere else. It is tied to its parent by the session the
	// attach ARRIVED on — auto-attach is re-armed per target and flattened, so this event is
	// delivered on the session that frames it and nowhere else. Nothing about the child's url says
	// who framed it, and arrival order is not reliable (see the popup comment above).
	if params.TargetInfo.Type == "iframe" {
		d.mu.Lock()
		if known, ok := d.cdpToSession[event.Session]; ok {
			d.cdpToSession[params.SessionID] = known
			// An out-of-process frame's id is its target id, which is how a paused request from it,
			// and a window it opens, are traced to this session.
			d.targets[params.TargetInfo.TargetID] = known
			if entry, live := d.sessions[known]; live {
				entry.frames[params.SessionID] = frameRef{
					target: params.TargetInfo.TargetID,
					parent: event.Session,
				}
			}
		}
		d.mu.Unlock()
		// A framed login form that cannot fetch is the case this pillar exists for, so the frame's
		// log is listened to as well as the page's, and it gets the ferry too.
		d.watchCSP(ctx, params.SessionID)
		d.armFerry(ctx, params.SessionID)
		// For the frames nested in this one that stay in its process.
		_, _ = d.conn.Call(ctx, params.SessionID, "Page.enable", nil)
	}

	// In agent mode a new target is BLOCKED, not opened and then watched: a headless popup is
	// invisible by construction. This close, of a target still paused, is what keeps the request from
	// going out: in the new headless mode --block-new-web-contents does not.
	//
	// In a visible window the person's own popup is the exception: it is let through and resumed, and
	// EndPerson closes it. The agent's popup stays closed while PAUSED (a resumed page has already
	// run its first script), so that close must stay before any resume below.
	// An embedded driver blocks no windows: the tabs around it are the owner's.
	if params.TargetInfo.Type == "page" && params.TargetInfo.OpenerID != "" && !d.embedded {
		if d.visible && owner != "" && d.personHolds(owner) {
			d.keepForPerson(ctx, params.TargetInfo.TargetID, params.SessionID, params.WaitingForDebugger)
			return
		}
		d.closeWindow(ctx, owner, params.TargetInfo.TargetID)
		return
	}

	resume := func(ctx context.Context) {
		if params.WaitingForDebugger {
			_, _ = d.conn.Call(ctx, params.SessionID, "Runtime.runIfWaitingForDebugger", nil)
		}
	}
	switch {
	case ours:
		resume(ctx)
	// A window with no opener, while a person drives the visible one, is theirs (noopener, Ctrl+T).
	case d.personAtWindow():
		d.keepForPerson(ctx, params.TargetInfo.TargetID, params.SessionID, params.WaitingForDebugger)
	case len(pending) == 0:
		d.closeWindow(ctx, "", params.TargetInfo.TargetID)
	default:
		// The attach can arrive before Target.createTarget answers. The target stays paused while
		// that is waited for, off the event loop.
		go func() {
			for _, answered := range pending {
				<-answered
			}
			ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
			defer cancel()
			d.mu.Lock()
			made := d.created[params.TargetInfo.TargetID]
			d.mu.Unlock()
			if made {
				resume(ctx)
				return
			}
			d.closeWindow(ctx, "", params.TargetInfo.TargetID)
		}()
	}
}

// noteFirstPage remembers the first page that ever reports its state: the browser's own startup page,
// which nobody asked for and which stays.
func (d *Driver) noteFirstPage(event cdp.Event) {
	var params struct {
		TargetInfo struct {
			TargetID string `json:"targetId"`
			Type     string `json:"type"`
		} `json:"targetInfo"`
	}
	if err := json.Unmarshal(event.Params, &params); err != nil || params.TargetInfo.Type != "page" {
		return
	}
	d.mu.Lock()
	defer d.mu.Unlock()
	if d.firstPage == "" {
		d.firstPage = params.TargetInfo.TargetID
	}
}

// judgePage says whether a page with no opener stays: the browser's startup page (the first to
// report, or one attached before the driver asked for any page) or a page the driver made. A window
// being visible changes nothing: the agent's popup stays blocked. pending is the creations still
// unanswered, one of which may turn out to be this target's.
func (d *Driver) judgePage(target string) (ours bool, pending []chan struct{}) {
	d.mu.Lock()
	defer d.mu.Unlock()
	if !d.askedForPage || d.created[target] || target == d.firstPage {
		return true, nil
	}
	for answered := range d.creating {
		pending = append(pending, answered)
	}
	return false, pending
}

// creatingPage is told that a Target.createTarget is about to be sent. The returned function takes
// its answer: the new target's id, or "" when there is none.
func (d *Driver) creatingPage() func(target string) {
	answered := make(chan struct{})
	d.mu.Lock()
	defer d.mu.Unlock()
	d.askedForPage = true
	d.creating[answered] = true
	return func(target string) {
		d.mu.Lock()
		defer d.mu.Unlock()
		if target != "" {
			d.created[target] = true
		}
		delete(d.creating, answered)
		close(answered)
	}
}

const newWindowDetail = "a page tried to open a new window; agent mode does not have one to show"

// onWindowOpen records that a page tried to open a window. It arrives on the opener's session and
// before the new target attaches, so the act that caused it hears of it whatever happens to the
// target. An embedded driver blocks no windows, and the person's own popup is theirs.
func (d *Driver) onWindowOpen(event cdp.Event) {
	if d.embedded {
		return
	}
	d.mu.Lock()
	owner, visible := d.cdpToSession[event.Session], d.visible
	d.mu.Unlock()
	if visible && owner != "" && d.personHolds(owner) {
		return
	}
	d.mu.Lock()
	d.announced = append(d.announced, announcedWindow{owner: owner, at: time.Now()})
	d.mu.Unlock()
	d.recordSessionRefusal(owner, browser.ConsequenceNewTarget, newWindowDetail)
}

// takeAnnounced reports whether this window was already recorded, and forgets it. An owner of "" is a
// window nobody can name, which matches any.
func (d *Driver) takeAnnounced(owner browser.SessionID) bool {
	d.mu.Lock()
	defer d.mu.Unlock()
	d.announced = slices.DeleteFunc(d.announced, func(window announcedWindow) bool {
		return time.Since(window.at) > windowPairing
	})
	for i, window := range d.announced {
		if owner == "" || window.owner == owner {
			d.announced = slices.Delete(d.announced, i, i+1)
			return true
		}
	}
	return false
}

// closeWindow records a new window, unless its announcement already did, and closes it.
func (d *Driver) closeWindow(ctx context.Context, owner browser.SessionID, target string) {
	if !d.takeAnnounced(owner) {
		d.recordSessionRefusal(owner, browser.ConsequenceNewTarget, newWindowDetail)
	}
	_, _ = d.conn.Call(ctx, cdp.BrowserSession, "Target.closeTarget", map[string]any{
		"targetId": target,
	})
}

// onDetached forgets a frame that went away.
//
// Without it a navigation would leave the previous document's frames on the session forever, and
// each snapshot would spend a round trip on them. Bookkeeping: a stale entry gives a slower reading
// and a growing map, not a wrong one.
func (d *Driver) onDetached(event cdp.Event) {
	var params struct {
		SessionID cdp.SessionID `json:"sessionId"`
	}
	if err := json.Unmarshal(event.Params, &params); err != nil {
		return
	}
	d.mu.Lock()
	var gone func(browser.SessionID)
	var goneID browser.SessionID
	if owner, ok := d.cdpToSession[params.SessionID]; ok {
		if entry, live := d.sessions[owner]; live {
			if frame, framed := entry.frames[params.SessionID]; framed {
				delete(d.targets, frame.target)
			}
			delete(entry.frames, params.SessionID)
			// An attached embedded tab whose own CDP session was detached by the browser: the person
			// closed it. Our DetachEmbedded sets entry.detached first, so it never lands here.
			if d.embedded && !entry.detached && entry.cdp == params.SessionID && d.onGone != nil {
				gone, goneID = d.onGone, owner
			}
		}
	}
	delete(d.cdpToSession, params.SessionID)
	d.mu.Unlock()
	if gone != nil {
		gone(goneID)
	}
}

// Open creates a target, arms it while it is still paused, and only then navigates.
func (d *Driver) Open(ctx context.Context, req browser.OpenRequest) (browser.Session, error) {
	// An embedded driver has no target of its own to create; the check is first so that nothing, not
	// even the sweep wait, can lead to Target.createTarget on someone else's browser.
	if d.embedded {
		return browser.Session{}, ErrEmbeddedOpen
	}
	// Before a target exists, let alone navigates: the profile is swept on open, and nothing may
	// render while a worker somebody else registered is still live.
	if err := d.waitForSweep(ctx); err != nil {
		return browser.Session{}, err
	}

	targetID, cdpSession, err := d.createPage(ctx)
	if err != nil {
		return browser.Session{}, err
	}
	// Every way out of here that does not hand the caller a usable session takes the tab with it: an
	// error return carries no id, so nobody else could ever close it.
	return d.arm(ctx, targetID, cdpSession, req.URL, func(closing context.Context) {
		_, _ = d.conn.Call(closing, cdp.BrowserSession, "Target.closeTarget", map[string]any{
			"targetId": targetID,
		})
	})
}

// arm is what Open and Adopt share once a page session exists: arm the target while it is still on
// about:blank, register it, navigate, and report where it landed.
//
// release is how a target that never got registered is let go of — closed for a tab we made, detached
// for one that belongs to somebody else. Once the session is registered the ordinary Close does the
// whole teardown.
func (d *Driver) arm(ctx context.Context, targetID string, cdpSession cdp.SessionID, url string,
	release func(context.Context)) (browser.Session, error) {
	target := struct{ TargetID string }{TargetID: targetID}

	var registered browser.SessionID
	keep := false
	defer func() {
		if keep {
			return
		}
		closing, cancel := context.WithTimeout(context.Background(), fenceCallTimeout)
		defer cancel()
		if registered != "" {
			if d.embedded {
				d.dropEmbedded(closing, registered)
			} else {
				_ = d.Close(closing, registered)
			}
			return
		}
		release(closing)
	}()

	if _, err := d.conn.Call(ctx, cdpSession, "Page.enable", nil); err != nil {
		return browser.Session{}, fmt.Errorf("enabling page domain: %w", err)
	}
	// Best effort, both of them. Without lifecycle events a wait falls back to the load event, which
	// is earlier than it should be but not wrong.
	_, _ = d.conn.Call(ctx, cdpSession, "Page.setLifecycleEventsEnabled", map[string]any{"enabled": true})
	d.watchCSP(ctx, cdpSession)
	// Before the navigation, because the shim has to be in place before the document that will use
	// it exists. Arming after would leave the first page — the one the agent asked for — unserved.
	d.armFerry(ctx, cdpSession)
	d.mu.Lock()
	visible := d.visible
	d.mu.Unlock()
	if visible {
		// Before the navigation too: the first document has to come up with its panel.
		d.armPanel(ctx, cdpSession)
	}
	mainFrame := d.mainFrameOf(ctx, cdpSession)

	d.mu.Lock()
	d.counter++
	id := browser.SessionID(fmt.Sprintf("s%d", d.counter))
	entry := &session{
		id:           id,
		target:       target.TargetID,
		cdp:          cdpSession,
		mode:         browser.ModeAgent,
		requested:    url,
		frameID:      mainFrame,
		refs:         map[string]nodeKey{},
		refByNode:    map[nodeKey]string{},
		frames:       map[cdp.SessionID]frameRef{},
		lastReported: map[string]browser.Element{},
		// Anything refused before this session existed belongs to the sweep or to another session.
		reportedUpTo: d.blockSeq,
	}
	if visible {
		entry.panel = newPanelState()
	}
	if d.personBegun {
		// A person was handed the browser while this target was being made. The sole-session check
		// did not see it, so it is refused here, before anything navigates with the fence lifted.
		d.mu.Unlock()
		return browser.Session{}, browser.ErrPersonIsDriving
	}
	d.sessions[id] = entry
	d.targets[target.TargetID] = id
	d.cdpToSession[cdpSession] = id
	d.mu.Unlock()
	registered = id
	if visible {
		d.adoptPanelWorlds(cdpSession)
	}

	// Counted BEFORE the navigation, so a refusal the fence raises while the navigation is in
	// flight is attributable to it and not lost.
	before := d.refusalCount()

	// Subscribed before the navigate call for the same reason: a page that finishes quickly would
	// otherwise fire everything worth hearing before anything was listening.
	ready := d.watchPage(cdpSession, mainFrame)
	defer ready.stop()

	navigated, err := d.conn.Call(ctx, cdpSession, "Page.navigate", map[string]any{"url": url})
	if err != nil {
		return browser.Session{}, fmt.Errorf("navigating: %w", err)
	}
	var outcome struct {
		ErrorText string `json:"errorText"`
	}
	if err := json.Unmarshal(navigated, &outcome); err != nil {
		return browser.Session{}, err
	}

	if outcome.ErrorText != "" {
		if refused := d.openRefusal(ctx, id, mainFrame, url, before); refused != nil {
			// An ANSWER rather than an error: the agent asked for a url this profile does not admit.
			// The session is closed again before answering (keep stays false) and holds no slot.
			return browser.Session{
				ID:           id,
				Mode:         entry.mode,
				RequestedURL: entry.requested,
				Closed:       true,
				Refusal: &browser.Refusal{
					Consequence: refused.Consequence,
					Detail: blockDetail(refused.Consequence, refused.Detail) +
						"; the session was closed, open another URL",
					Origin: refused.Origin,
					Next:   browser.NextNone,
				},
			}, nil
		}
		return browser.Session{}, fmt.Errorf("navigating to %s: %w", url, browser.LoadFailed(outcome.ErrorText))
	}

	stillLoading := d.awaitReady(ctx, ready, entry)
	d.readTargetInfo(ctx, entry)
	final, title := d.placeOf(entry)
	keep = true
	return browser.Session{
		ID:           id,
		Mode:         entry.mode,
		RequestedURL: entry.requested,
		FinalURL:     final,
		Title:        title,
		StillLoading: stillLoading,
		Status:       d.statusOf(entry),
	}, nil
}

// placeOf is where the page is and what it is called, under the lock: Snapshot and readTargetInfo
// write them from whichever goroutine is serving that call.
func (d *Driver) placeOf(entry *session) (final, title string) {
	d.mu.Lock()
	defer d.mu.Unlock()
	return entry.final, entry.title
}

// notePlace records a non-empty url and title under the lock and returns what is now held.
func (d *Driver) notePlace(entry *session, final, title string) (string, string) {
	d.mu.Lock()
	defer d.mu.Unlock()
	if final != "" {
		entry.final = final
	}
	if title != "" {
		entry.title = title
	}
	return entry.final, entry.title
}

// statusOf is the page's HTTP status under the lock, or 0 when nothing said it.
func (d *Driver) statusOf(entry *session) int {
	d.mu.Lock()
	defer d.mu.Unlock()
	return entry.status
}

// readTargetInfo asks the browser where the target actually ended up.
//
// Not cosmetic: the trust decision is a conjunction over the requested url AND the final one, and a
// redirect is the case that rule exists for. Reporting back the url we asked for would look correct
// and make that decision impossible.
func (d *Driver) readTargetInfo(ctx context.Context, entry *session) {
	result, err := d.conn.Call(ctx, cdp.BrowserSession, "Target.getTargetInfo", map[string]any{
		"targetId": entry.target,
	})
	if err != nil {
		return
	}
	var info struct {
		TargetInfo struct {
			URL   string `json:"url"`
			Title string `json:"title"`
		} `json:"targetInfo"`
	}
	if err := json.Unmarshal(result, &info); err != nil {
		return
	}
	d.mu.Lock()
	defer d.mu.Unlock()
	if info.TargetInfo.URL != "" {
		entry.final = info.TargetInfo.URL
	}
	entry.title = info.TargetInfo.Title
}

type attachment struct {
	session cdp.SessionID
	target  string
}

// createPage opens a blank target and returns it once it is attached.
//
// Blank, and navigated afterwards. Creating the target with the destination url would race the
// interception: the target would begin loading before there is a session to answer for it (a
// TOCTOU window).
func (d *Driver) createPage(ctx context.Context) (string, cdp.SessionID, error) {
	attached := make(chan attachment, 4)
	cancel := d.conn.OnEvent(func(event cdp.Event) {
		if event.Method != "Target.attachedToTarget" {
			return
		}
		var params struct {
			SessionID  cdp.SessionID `json:"sessionId"`
			TargetInfo struct {
				TargetID string `json:"targetId"`
				Type     string `json:"type"`
			} `json:"targetInfo"`
		}
		if err := json.Unmarshal(event.Params, &params); err != nil {
			return
		}
		if params.TargetInfo.Type != "page" {
			return
		}
		select {
		case attached <- attachment{session: params.SessionID, target: params.TargetInfo.TargetID}:
		default:
		}
	})
	defer cancel()

	// The same startup race as the person's window has: over the pipe a tab made before the browser's
	// own window exists never loads. See tabWatch.
	var session cdp.SessionID
	targetID, err := d.tabs.makeLive(ctx, func(ctx context.Context) (string, error) {
		var target struct {
			TargetID string `json:"targetId"`
		}
		answered := d.creatingPage()
		created, err := d.conn.Call(ctx, cdp.BrowserSession, "Target.createTarget", map[string]any{
			"url": "about:blank",
		})
		var unreadable error
		if err == nil {
			unreadable = json.Unmarshal(created, &target)
		}
		answered(target.TargetID)
		if err != nil {
			return "", fmt.Errorf("creating target: %w", err)
		}
		if unreadable != nil {
			return "", unreadable
		}
		session, err = d.sessionFor(ctx, target.TargetID, attached)
		return target.TargetID, err
	}, func(ctx context.Context, id string) {
		_, _ = d.conn.Call(ctx, cdp.BrowserSession, "Target.closeTarget", map[string]any{"targetId": id})
	})
	if err != nil {
		return "", "", err
	}
	return targetID, session, nil
}

// sessionFor waits for the auto-attach of a target we just created. It does NOT call
// Target.attachToTarget: auto-attach is already on from Connect, and attaching a second time would
// produce a second session for the same target, which is how a fence ends up armed on one of them.
func (d *Driver) sessionFor(ctx context.Context, targetID string, attached <-chan attachment) (cdp.SessionID, error) {
	deadline := time.After(20 * time.Second)
	for {
		select {
		case got := <-attached:
			if got.target == targetID {
				return got.session, nil
			}
		case <-deadline:
			return "", errors.New("chrome: the target never attached")
		case <-ctx.Done():
			return "", ctx.Err()
		}
	}
}

func (d *Driver) lookup(id browser.SessionID) (*session, error) {
	d.mu.Lock()
	defer d.mu.Unlock()
	entry, ok := d.sessions[id]
	if !ok {
		return nil, browser.ErrNoSuchSession
	}
	if d.owner != nil {
		d.owner.touch()
	}
	return entry, nil
}

// Screenshot returns PNG bytes.
func (d *Driver) Screenshot(ctx context.Context, id browser.SessionID) ([]byte, error) {
	d.gate.RLock()
	defer d.gate.RUnlock()
	defer d.verbRunning()()
	entry, err := d.lookupAttached(id)
	if err != nil {
		return nil, err
	}
	// The page in front of a person is theirs, and for a login it is a password half-typed.
	if d.personHolds(id) {
		return nil, browser.ErrPersonIsDriving
	}
	defer d.hidePanel(ctx, entry)()
	result, err := d.conn.Call(ctx, entry.cdp, "Page.captureScreenshot", map[string]any{"format": "png"})
	if err != nil {
		return nil, err
	}
	var payload struct {
		Data string `json:"data"`
	}
	if err := json.Unmarshal(result, &payload); err != nil {
		return nil, err
	}
	return base64.StdEncoding.DecodeString(payload.Data)
}

// Handoff marks the session as the person's.
//
// The relaunch itself belongs to the núcleo, not here: the process is discarded and a headful one is
// started over the SAME profile, and this driver deliberately does not know where profiles live.
// What this does is close the agent's session gracefully, because a hard kill loses the last writes
// to the profile, which is the identity the person is about to use.
func (d *Driver) Handoff(ctx context.Context, id browser.SessionID, reason string) (browser.HandoffTicket, error) {
	entry, err := d.lookup(id)
	if err != nil {
		return browser.HandoffTicket{}, err
	}
	// Under the lock, because Act reads it: this write is what stops the agent, and a stop that
	// races the act it is stopping is not one.
	d.mu.Lock()
	entry.mode = browser.ModeHuman
	final := entry.final
	d.mu.Unlock()
	return browser.HandoffTicket{
		SessionID: id,
		Mode:      browser.ModeHuman,
		URL:       final,
		Reason:    reason,
	}, nil
}

// dropEmbedded forgets a session whose Adopt was refused or failed. The tab is the shell's, so it
// is detached from and never closed.
func (d *Driver) dropEmbedded(ctx context.Context, id browser.SessionID) {
	entry, err := d.lookup(id)
	if err != nil {
		return
	}
	if entry.panel != nil {
		d.endPanel(entry.panel, browser.PanelSessionClosed)
	}
	_ = d.DetachEmbedded(ctx, id)
	d.mu.Lock()
	defer d.mu.Unlock()
	delete(d.sessions, id)
	for target, owner := range d.targets {
		if owner == id {
			delete(d.targets, target)
		}
	}
}

// Close ends one session's target.
func (d *Driver) Close(ctx context.Context, id browser.SessionID) error {
	// The owner's tab is not ours to close: closing the session lets go of it, human-marked or not.
	if d.owner != nil {
		return d.detachOwner(ctx, id)
	}
	entry, err := d.lookup(id)
	if err != nil {
		return err
	}
	// Before the target goes: Chromium then reports it destroyed, and that is not the person closing
	// the window.
	if entry.panel != nil {
		d.endPanel(entry.panel, browser.PanelSessionClosed)
	}
	_, callErr := d.conn.Call(ctx, cdp.BrowserSession, "Target.closeTarget", map[string]any{
		"targetId": entry.target,
	})
	// Before the session is forgotten, because forgetAttachments reads it. A session that closes
	// without this leaves the agent's own words on the disk of a machine it was never asked to
	// write to.
	d.forgetAttachments(entry)
	// A person whose session closes has nothing left to drive: the fence comes back with it.
	if state := d.person.Load(); state != nil && state.session == id {
		if d.person.CompareAndSwap(state, nil) && state.unsubscribe != nil {
			state.unsubscribe()
		}
	}
	d.mu.Lock()
	delete(d.sessions, id)
	// Viewers of this session's screencast return ErrNoSuchSession.
	if cast, ok := d.casts[entry.cdp]; ok {
		cast.end()
		delete(d.casts, entry.cdp)
	}
	// Everything that points at this session, not only the page's own entries: a frame Chromium ran
	// out of process and a popup traced to its opener each left one, and so did every execution
	// context the ferry placed. Left behind they are a map that only grows for the life of the
	// browser.
	for target, owner := range d.targets {
		if owner == id {
			delete(d.targets, target)
		}
	}
	owned := map[cdp.SessionID]bool{entry.cdp: true}
	for on, owner := range d.cdpToSession {
		if owner == id {
			owned[on] = true
			delete(d.cdpToSession, on)
		}
	}
	for on := range entry.frames {
		owned[on] = true
	}
	for key := range d.contexts {
		if owned[key.session] {
			delete(d.contexts, key)
		}
	}
	d.mu.Unlock()
	return callErr
}
