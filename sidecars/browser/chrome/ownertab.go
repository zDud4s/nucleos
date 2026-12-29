// §spec agente-nas-abas-do-dono

package chrome

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/url"
	"strings"
	"sync"
	"time"

	"nucleosbrowser/browser"
	"nucleosbrowser/cdp"
	"nucleosbrowser/fence"
)

// Owner-tab attach: this driver works in ONE tab of the owner's own browser. The wire contract is in
// package browser (ownertab.go); this file is the CDP side of it.
//
// What keeps it contained, in order of how much it is trusted:
//   - the connection refuses Target.createTarget, Storage.* and the cookie dumps before the command is
//     written, so a bug elsewhere cannot reach them;
//   - only the tab's own CDP session exists (no auto-attach), so no other target is ever driven;
//   - Fetch is enabled on that session alone, for main-frame Documents alone: a navigation to a site
//     outside the lease's authorized set is HELD until the daemon answers.

// ownerState is the per-driver state of an owner-tab attach. nil on every other driver.
type ownerState struct {
	// idle and hold are fields so a test can shorten them.
	idle time.Duration
	hold time.Duration
	// authorize false models "no authorization callback wired": every cross-site navigation is denied
	// at once instead of waiting for a daemon that will not answer.
	authorize bool

	mu      sync.Mutex
	sites   map[string]bool
	pending map[string]*pendingNav
	// released are the ids another wait's authorized sites let through; a late allow for one is fine.
	released map[string]bool
	queue    []browser.SuspendedNavigation
	wake     chan struct{}
	seq      int
	timer    *time.Timer
	// busy counts the verbs running now; the idle clock does not expire while it is above zero.
	busy   int
	done   chan struct{}
	closed bool
	// human is set once the owner took the tab back: every verb that starts later is refused, one
	// already in flight completes, and the detach that follows is not a verb.
	human   bool
	holders sync.WaitGroup
}

type pendingNav struct {
	ch   chan bool
	site string
}

func newOwnerState() *ownerState {
	return &ownerState{
		idle:      browser.OwnerIdleTimeout,
		hold:      browser.OwnerNavigationHold,
		authorize: true,
		sites:     map[string]bool{},
		pending:   map[string]*pendingNav{},
		released:  map[string]bool{},
		wake:      make(chan struct{}),
		done:      make(chan struct{}),
	}
}

// touch restarts the idle clock. Called by every verb through Driver.lookup.
func (o *ownerState) touch() {
	o.mu.Lock()
	defer o.mu.Unlock()
	if o.timer != nil && !o.closed {
		o.timer.Reset(o.idle)
	}
}

// verbRunning holds the owner-tab idle clock for as long as a verb runs: a long act is use, not
// idleness. Call the returned func when the verb ends; the clock starts again from there.
func (d *Driver) verbRunning() func() {
	o := d.owner
	if o == nil {
		return func() {}
	}
	o.mu.Lock()
	o.busy++
	o.mu.Unlock()
	return func() {
		o.mu.Lock()
		defer o.mu.Unlock()
		o.busy--
		if o.timer != nil && !o.closed {
			o.timer.Reset(o.idle)
		}
	}
}

// shutdown ends the state: every held navigation is failed (the holders do it) and no new one is held.
// Idempotent. It returns once every holder has answered its request, so the caller may detach after.
func (o *ownerState) shutdown() {
	o.mu.Lock()
	if !o.closed {
		o.closed = true
		if o.timer != nil {
			o.timer.Stop()
		}
		close(o.done)
	}
	o.mu.Unlock()
	o.holders.Wait()
}

// ConnectOwner returns a Driver that can attach to exactly one tab of a browser that belongs to the
// owner. Unlike [Connect] and [ConnectEmbedded] it arms nothing at browser level: no auto-attach, no
// browser-wide interception, no scratch page. Everything it does is on the one tab's session.
func ConnectOwner(_ context.Context, conn *cdp.Conn) (*Driver, error) {
	// Before the first call, so there is no moment at which the connection could send any of them.
	conn.Refuse(refusedInOwnerTab)

	driver := newDriver(conn, fence.Policy{})
	// embedded: Open is refused (the driver never creates a target) and a tab that goes away is
	// reported through onGone.
	driver.embedded = true
	driver.owner = newOwnerState()
	close(driver.swept)
	return driver, nil
}

// refusedInOwnerTab is what an owner-tab connection never sends: a new window, any browser storage
// command, and the two commands that dump every cookie the owner has.
func refusedInOwnerTab(method string) bool {
	return method == "Target.createTarget" ||
		strings.HasPrefix(method, "Storage.") ||
		method == "Network.getCookies" ||
		method == "Network.getAllCookies"
}

// ownerRefusal is the verbs an owner tab does not have. nil for every driver but an owner one.
func (d *Driver) ownerRefusal(kind browser.ActionKind) *browser.Refusal {
	if d.owner == nil || kind != browser.ActionUpload {
		return nil
	}
	return &browser.Refusal{
		Consequence: browser.ConsequenceNotApplicable,
		Detail:      "this is the owner's own tab: files are not attached to it",
		Next:        browser.NextNone,
	}
}

// AttachOwner attaches to the tab named by targetID, interposes the navigation hold on it and
// registers the session. It does not navigate: the tab stays where the owner left it. It returns the
// session and the tab's site, which seeds the authorized set.
//
// The caller has already checked the id against the browser's /json/list; the type is checked again
// here from the browser's own answer, because that is the one that is not stale.
func (d *Driver) AttachOwner(ctx context.Context, targetID string) (browser.Session, string, error) {
	if d.owner == nil {
		return browser.Session{}, "", errors.New("chrome: AttachOwner is for an owner driver")
	}
	d.mu.Lock()
	busy := len(d.sessions) > 0
	d.mu.Unlock()
	if busy {
		return browser.Session{}, "", browser.ErrTabBusy
	}

	info, err := d.targetInfo(ctx, targetID)
	if err != nil {
		return browser.Session{}, "", err
	}
	if info.Type != "page" {
		return browser.Session{}, "", browser.ErrNoSuchTarget
	}

	cdpSession, err := d.attachTab(ctx, targetID)
	if err != nil {
		return browser.Session{}, "", err
	}
	// From here on a failure lets go of the tab, which is the owner's and is never closed.
	registered := false
	defer func() {
		if !registered {
			d.releaseTab(cdpSession)
		}
	}()

	if _, err := d.conn.Call(ctx, cdpSession, "Page.enable", nil); err != nil {
		return browser.Session{}, "", fmt.Errorf("enabling page domain: %w", err)
	}
	_, _ = d.conn.Call(ctx, cdpSession, "Page.setLifecycleEventsEnabled", map[string]any{"enabled": true})

	mainFrame := d.mainFrameOf(ctx, cdpSession)
	if mainFrame == "" {
		// Without the main frame the hold cannot tell it from an iframe: fail closed.
		return browser.Session{}, "", fmt.Errorf("%w: the tab's main frame is unknown", browser.ErrFenceNotAttached)
	}
	if err := d.holdNavigations(ctx, cdpSession); err != nil {
		return browser.Session{}, "", err
	}

	site := siteOfURL(info.URL)
	o := d.owner
	o.mu.Lock()
	if site != "" {
		o.sites[site] = true
	}
	o.mu.Unlock()

	d.mu.Lock()
	d.counter++
	id := browser.SessionID(fmt.Sprintf("s%d", d.counter))
	entry := &session{
		id:           id,
		target:       targetID,
		cdp:          cdpSession,
		mode:         browser.ModeAgent,
		requested:    info.URL,
		final:        info.URL,
		title:        info.Title,
		frameID:      mainFrame,
		refs:         map[string]nodeKey{},
		refByNode:    map[nodeKey]string{},
		frames:       map[cdp.SessionID]frameRef{},
		lastReported: map[string]browser.Element{},
		reportedUpTo: d.blockSeq,
	}
	d.sessions[id] = entry
	d.targets[targetID] = id
	d.cdpToSession[cdpSession] = id
	d.mu.Unlock()
	registered = true

	o.mu.Lock()
	o.timer = time.AfterFunc(o.idle, func() { d.idleExpired(id) })
	o.mu.Unlock()

	return browser.Session{
		ID:           id,
		Mode:         browser.ModeAgent,
		RequestedURL: info.URL,
		FinalURL:     info.URL,
		Title:        info.Title,
	}, site, nil
}

type tabInfo struct {
	Type  string `json:"type"`
	URL   string `json:"url"`
	Title string `json:"title"`
}

// targetInfo is what the browser itself says the target is.
func (d *Driver) targetInfo(ctx context.Context, targetID string) (tabInfo, error) {
	result, err := d.conn.Call(ctx, cdp.BrowserSession, "Target.getTargetInfo", map[string]any{"targetId": targetID})
	if err != nil {
		return tabInfo{}, fmt.Errorf("reading the target: %w", err)
	}
	var reply struct {
		TargetInfo tabInfo `json:"targetInfo"`
	}
	if err := json.Unmarshal(result, &reply); err != nil {
		return tabInfo{}, err
	}
	return reply.TargetInfo, nil
}

// attachTab opens the CDP session on the tab, flattened, with no auto-attach.
func (d *Driver) attachTab(ctx context.Context, targetID string) (cdp.SessionID, error) {
	attached, err := d.conn.Call(ctx, cdp.BrowserSession, "Target.attachToTarget", map[string]any{
		"targetId": targetID,
		"flatten":  true,
	})
	if err != nil {
		return "", fmt.Errorf("attaching to target: %w", err)
	}
	var reply struct {
		SessionID cdp.SessionID `json:"sessionId"`
	}
	if err := json.Unmarshal(attached, &reply); err != nil {
		return "", err
	}
	if reply.SessionID == "" {
		return "", errors.New("chrome: attaching to target returned no session")
	}
	return reply.SessionID, nil
}

// releaseTab lets go of the CDP session without touching the tab.
func (d *Driver) releaseTab(cdpSession cdp.SessionID) {
	ctx, cancel := context.WithTimeout(context.Background(), fenceCallTimeout)
	defer cancel()
	_, _ = d.conn.Call(ctx, cdpSession, "Fetch.disable", nil)
	_, _ = d.conn.Call(ctx, cdp.BrowserSession, "Target.detachFromTarget", map[string]any{
		"sessionId": string(cdpSession),
	})
}

// holdNavigations turns the interception on for THIS session and for Documents only. Fatal: a tab
// whose navigations are not held is a tab with a hole in the fence.
func (d *Driver) holdNavigations(ctx context.Context, cdpSession cdp.SessionID) error {
	_, err := d.conn.Call(ctx, cdpSession, "Fetch.enable", map[string]any{
		"patterns": []map[string]any{{
			"urlPattern":   "*",
			"resourceType": "Document",
			"requestStage": "Request",
		}},
	})
	if err != nil {
		return fmt.Errorf("%w: holding navigations: %v", browser.ErrFenceNotAttached, err)
	}
	return nil
}

// siteOfURL is the site (eTLD+1) of an http(s) url, "scheme:" for any other scheme, and "" for
// something that is not a url at all.
func siteOfURL(raw string) string {
	parsed, err := url.Parse(raw)
	if err != nil || parsed.Scheme == "" {
		return ""
	}
	switch strings.ToLower(parsed.Scheme) {
	case "http", "https":
		if parsed.Hostname() == "" {
			return ""
		}
		return siteOf(parsed.Hostname())
	}
	return strings.ToLower(parsed.Scheme) + ":"
}

// ownerPaused answers a paused request of an owner tab. Every path answers it: a request nobody
// answers wedges the renderer in the owner's own browser.
func (d *Driver) ownerPaused(on cdp.SessionID, paused fetchPaused) {
	ctx, cancel := context.WithTimeout(context.Background(), fenceCallTimeout)
	defer cancel()

	if paused.atResponseStage() {
		d.answerOrFail(ctx, on, paused.RequestID, "Fetch.continueResponse", map[string]any{"requestId": paused.RequestID})
		return
	}
	pass := func() {
		d.answerOrFail(ctx, on, paused.RequestID, "Fetch.continueRequest", map[string]any{"requestId": paused.RequestID})
	}
	if !isDocumentType(paused.ResourceType) {
		pass()
		return
	}

	d.mu.Lock()
	owner, known := d.cdpToSession[on]
	entry := d.sessions[owner]
	var frameID string
	if known && entry != nil {
		frameID = entry.frameID
	}
	d.mu.Unlock()
	// A navigation failed here without being held is one the owner's act has to hear about.
	stopped := func(session browser.SessionID, counts bool) {
		d.record(blockRecord{
			Session: session, Consequence: browser.ConsequenceOffAllowlist,
			Method: paused.Request.Method, URL: paused.Request.URL, Counts: counts,
		})
		d.failRequest(ctx, on, paused.RequestID)
	}
	if !known || entry == nil {
		// Failed without being held: the block counts, so the act that caused it is told.
		stopped("", true)
		return
	}

	if paused.FrameID != frameID {
		// The main frame can be replaced; ask before deciding this is an iframe. An iframe is not the
		// owner's navigation and is left alone.
		fresh := d.mainFrameOf(ctx, on)
		if fresh == "" {
			stopped(owner, true)
			return
		}
		d.mu.Lock()
		entry.frameID = fresh
		d.mu.Unlock()
		if paused.FrameID != fresh {
			pass()
			return
		}
	}

	site := siteOfURL(paused.Request.URL)
	o := d.owner
	o.mu.Lock()
	if o.sites[site] {
		o.mu.Unlock()
		pass()
		return
	}
	if !o.authorize || o.closed {
		o.mu.Unlock()
		stopped(owner, true)
		return
	}
	o.seq++
	navID := fmt.Sprintf("n%d", o.seq)
	pending := &pendingNav{ch: make(chan bool, 1), site: site}
	o.pending[navID] = pending
	o.queue = append(o.queue, browser.SuspendedNavigation{
		ID:        navID,
		SessionID: owner,
		URL:       paused.Request.URL,
		Site:      site,
	})
	close(o.wake)
	o.wake = make(chan struct{})
	o.holders.Add(1)
	o.mu.Unlock()

	// Its own goroutine: event handlers run in order, so one that waits would stall every event of the
	// connection, including the answer to this very hold.
	go d.holdNavigation(on, paused.RequestID, navID, pending)
}

// holdNavigation waits for the daemon's verdict on one navigation and applies it.
func (d *Driver) holdNavigation(on cdp.SessionID, requestID, navID string, pending *pendingNav) {
	o := d.owner
	defer o.holders.Done()

	var allow bool
	timer := time.NewTimer(o.hold)
	defer timer.Stop()
	select {
	case allow = <-pending.ch:
	case <-o.done:
	case <-timer.C:
		o.mu.Lock()
		if _, still := o.pending[navID]; still {
			o.dropLocked(navID)
		} else {
			// Answered while the timer fired: the answer is what counts.
			allow = <-pending.ch
		}
		o.mu.Unlock()
	}

	ctx, cancel := context.WithTimeout(context.Background(), fenceCallTimeout)
	defer cancel()
	if allow {
		d.answerOrFail(ctx, on, requestID, "Fetch.continueRequest", map[string]any{"requestId": requestID})
		return
	}
	d.failRequest(ctx, on, requestID)
}

// dropLocked forgets a navigation. o.mu must be held.
func (o *ownerState) dropLocked(navID string) {
	delete(o.pending, navID)
	for i, queued := range o.queue {
		if queued.ID == navID {
			o.queue = append(o.queue[:i], o.queue[i+1:]...)
			break
		}
	}
}

// MarkOwnerHuman marks the tab as the owner's: verbs that start after this return
// [browser.ErrPersonIsDriving]. The daemon calls it BEFORE the detach, so a command still in flight
// may finish and the next ones are refused. Idempotent. Held navigations stay held until the detach.
func (d *Driver) MarkOwnerHuman(_ context.Context, id browser.SessionID) error {
	if _, err := d.ownerSession(id); err != nil {
		return err
	}
	d.owner.mu.Lock()
	d.owner.human = true
	d.owner.mu.Unlock()
	return nil
}

// ownerHuman reports whether MarkOwnerHuman was called.
func (o *ownerState) ownerHuman() bool {
	o.mu.Lock()
	defer o.mu.Unlock()
	return o.human
}

// ownerSession is lookup without the idle touch: the daemon's housekeeping calls are not a verb.
func (d *Driver) ownerSession(id browser.SessionID) (*session, error) {
	if d.owner == nil {
		return nil, browser.ErrNotOwnerSession
	}
	d.mu.Lock()
	defer d.mu.Unlock()
	entry, ok := d.sessions[id]
	if !ok {
		return nil, browser.ErrNoSuchSession
	}
	return entry, nil
}

// OwnerNavigations returns the suspended navigations not yet reported, waiting up to wait for one.
func (d *Driver) OwnerNavigations(ctx context.Context, id browser.SessionID, wait time.Duration) ([]browser.SuspendedNavigation, error) {
	if _, err := d.ownerSession(id); err != nil {
		return nil, err
	}
	if wait > browser.MaxOwnerWait {
		wait = browser.MaxOwnerWait
	}
	o := d.owner
	var expire <-chan time.Time
	if wait > 0 {
		timer := time.NewTimer(wait)
		defer timer.Stop()
		expire = timer.C
	}
	for {
		o.mu.Lock()
		if o.closed {
			o.mu.Unlock()
			return nil, browser.ErrNoSuchSession
		}
		if len(o.queue) > 0 {
			out := o.queue
			o.queue = nil
			o.mu.Unlock()
			return out, nil
		}
		wake := o.wake
		o.mu.Unlock()
		if expire == nil {
			return []browser.SuspendedNavigation{}, nil
		}
		select {
		case <-wake:
		case <-expire:
			return []browser.SuspendedNavigation{}, nil
		case <-o.done:
			return nil, browser.ErrNoSuchSession
		case <-ctx.Done():
			return nil, ctx.Err()
		}
	}
}

// AnswerOwnerNavigation lets a held navigation through, adding its site to the authorized set, or
// fails it.
func (d *Driver) AnswerOwnerNavigation(_ context.Context, id browser.SessionID, navID string, allow bool) error {
	if _, err := d.ownerSession(id); err != nil {
		return err
	}
	o := d.owner
	o.mu.Lock()
	pending, ok := o.pending[navID]
	if !ok {
		late := allow && o.released[navID]
		o.mu.Unlock()
		if late {
			return nil
		}
		return browser.ErrNoSuchNavigation
	}
	if allow {
		// Before the signal, so the redirect-free follow-up request is already inside the set.
		o.sites[pending.site] = true
	}
	o.dropLocked(navID)
	o.mu.Unlock()
	pending.ch <- allow
	return nil
}

// AuthorizeOwnerSites extends the authorized set. A navigation already held for one of the sites is
// let through.
func (d *Driver) AuthorizeOwnerSites(_ context.Context, id browser.SessionID, sites []string) error {
	if _, err := d.ownerSession(id); err != nil {
		return err
	}
	o := d.owner
	o.mu.Lock()
	for _, site := range sites {
		site = strings.ToLower(strings.TrimSpace(site))
		if site == "" {
			continue
		}
		if !strings.HasSuffix(site, ":") {
			site = siteOf(site)
		}
		o.sites[site] = true
	}
	var released []*pendingNav
	for navID, pending := range o.pending {
		if o.sites[pending.site] {
			released = append(released, pending)
			o.released[navID] = true
			o.dropLocked(navID)
		}
	}
	o.mu.Unlock()
	for _, pending := range released {
		pending.ch <- true
	}
	return nil
}

// detachOwner lets go of the tab: every held navigation is failed first, then the interception is
// lifted and the CDP session detached. The tab itself is never closed.
func (d *Driver) detachOwner(ctx context.Context, id browser.SessionID) error {
	entry, err := d.ownerSession(id)
	if err != nil {
		return err
	}
	d.owner.shutdown()

	_, _ = d.conn.Call(ctx, entry.cdp, "Fetch.disable", nil)
	_, callErr := d.conn.Call(ctx, cdp.BrowserSession, "Target.detachFromTarget", map[string]any{
		"sessionId": string(entry.cdp),
	})

	d.mu.Lock()
	d.forgetCDPWiring(id, entry)
	delete(d.sessions, id)
	delete(d.targets, entry.target)
	delete(d.cdpToSession, entry.cdp)
	d.mu.Unlock()
	if callErr != nil {
		return fmt.Errorf("detaching from target: %w", callErr)
	}
	return nil
}

// SetOwnerTimings overrides the idle detach and the navigation hold. Zero keeps the default. For
// tests and tuning; call before AttachOwner.
func (d *Driver) SetOwnerTimings(idle, hold time.Duration) {
	if d.owner == nil {
		return
	}
	d.owner.mu.Lock()
	defer d.owner.mu.Unlock()
	if idle > 0 {
		d.owner.idle = idle
	}
	if hold > 0 {
		d.owner.hold = hold
	}
}

// ReleaseOwner detaches whatever tab the driver holds. No-op when it holds none.
func (d *Driver) ReleaseOwner(ctx context.Context) {
	d.mu.Lock()
	ids := make([]browser.SessionID, 0, len(d.sessions))
	for id := range d.sessions {
		ids = append(ids, id)
	}
	d.mu.Unlock()
	for _, id := range ids {
		_ = d.detachOwner(ctx, id)
	}
}

// idleExpired is the idle clock running out: detach, and tell whoever registered for it. A held
// navigation means the daemon is mid-decision, so the clock starts again instead.
func (d *Driver) idleExpired(id browser.SessionID) {
	o := d.owner
	o.mu.Lock()
	if o.closed {
		o.mu.Unlock()
		return
	}
	// A running verb is not idleness either; verbRunning restarts the clock when it ends.
	if len(o.pending) > 0 || o.busy > 0 {
		o.timer.Reset(o.idle)
		o.mu.Unlock()
		return
	}
	o.mu.Unlock()

	ctx, cancel := context.WithTimeout(context.Background(), fenceCallTimeout)
	defer cancel()
	if err := d.detachOwner(ctx, id); err != nil && errors.Is(err, browser.ErrNoSuchSession) {
		return
	}
	d.mu.Lock()
	gone := d.onGone
	d.mu.Unlock()
	if gone != nil {
		gone(id)
	}
}
