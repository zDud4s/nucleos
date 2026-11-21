// §spec agente-nas-abas-do-dono

package pool

import (
	"context"
	"fmt"
	"strings"
	"sync"
	"time"

	"nucleosbrowser/browser"
	"nucleosbrowser/cdp"
	"nucleosbrowser/chrome"
)

// Owner-tab attach (wire contract in package browser, ownertab.go). Every attach gets its own CDP
// connection and its own chrome driver, so nothing it arms is shared with another tab, and ending it
// is closing one connection. The pool only routes: it checks the tab against the browser's own
// /json/list, keeps one attach per tab, and hands out an id in its own namespace.

// ownerInstance is the entry's driver for an owner tab. Close and Shutdown let go of the tab: they
// never close it, because it is the owner's.
type ownerInstance struct {
	*chrome.Driver
	conn *cdp.Conn
	done func()
	once sync.Once
}

// finish closes the connection and frees the tab's slot, once.
func (o *ownerInstance) finish() {
	o.once.Do(func() {
		_ = o.conn.Close()
		o.done()
	})
}

// Close detaches (the chrome driver does it for an owner session) and always frees the slot, even
// when the session had already detached on its own.
func (o *ownerInstance) Close(ctx context.Context, id browser.SessionID) error {
	err := o.Driver.Close(ctx, id)
	o.finish()
	return err
}

// Shutdown lets go of the tab. Idempotent.
func (o *ownerInstance) Shutdown(ctx context.Context) {
	o.Driver.ReleaseOwner(ctx)
	o.finish()
}

// ownerTuning, when set, shortens the owner-tab timings. A test seam.
type ownerTuning struct {
	idle, hold time.Duration
}

// AttachOwner attaches to one tab of the owner's browser and returns a session routable by every
// Pool verb.
func (p *Pool) AttachOwner(ctx context.Context, req browser.OwnerAttachRequest) (browser.OwnerAttachReply, error) {
	base, err := validateCDPHTTP(req.CDPHTTP)
	if err != nil {
		return browser.OwnerAttachReply{}, err
	}
	targetID := strings.TrimSpace(req.TargetID)
	if targetID == "" {
		return browser.OwnerAttachReply{}, fmt.Errorf("%w: target_id is required", browser.ErrBadAttach)
	}

	// The tab must be listed by the browser itself, and be a page.
	var targets []struct {
		ID   string `json:"id"`
		Type string `json:"type"`
	}
	if err := p.getJSON(ctx, base+"/json/list", &targets); err != nil {
		return browser.OwnerAttachReply{}, err
	}
	listed := false
	for _, target := range targets {
		if target.ID == targetID && target.Type == "page" {
			listed = true
			break
		}
	}
	if !listed {
		return browser.OwnerAttachReply{}, browser.ErrNoSuchTarget
	}

	key := base + "|" + targetID
	p.mu.Lock()
	if _, taken := p.ownerTabs[key]; taken {
		p.mu.Unlock()
		return browser.OwnerAttachReply{}, browser.ErrTabBusy
	}
	if p.ownerTabs == nil {
		p.ownerTabs = map[string]*ownerInstance{}
	}
	// A placeholder keeps the slot while the attach is in flight; it is replaced below.
	p.ownerTabs[key] = nil
	p.mu.Unlock()
	free := func() {
		p.mu.Lock()
		delete(p.ownerTabs, key)
		p.mu.Unlock()
	}
	ok := false
	defer func() {
		if !ok {
			free()
		}
	}()

	if err := p.reserve(); err != nil {
		return browser.OwnerAttachReply{}, err
	}
	defer p.unreserve()

	var version struct {
		WebSocketDebuggerURL string `json:"webSocketDebuggerUrl"`
	}
	if err := p.getJSON(ctx, base+"/json/version", &version); err != nil {
		return browser.OwnerAttachReply{}, err
	}
	if err := validateDebuggerURL(version.WebSocketDebuggerURL); err != nil {
		return browser.OwnerAttachReply{}, err
	}
	conn, err := cdp.Dial(version.WebSocketDebuggerURL, embeddedDialTimeout)
	if err != nil {
		return browser.OwnerAttachReply{}, fmt.Errorf("dialling the owner's browser: %w", err)
	}
	driver, err := chrome.ConnectOwner(ctx, conn)
	if err != nil {
		_ = conn.Close()
		return browser.OwnerAttachReply{}, err
	}
	p.mu.Lock()
	tuning := p.ownerTune
	p.mu.Unlock()
	if tuning != nil {
		driver.SetOwnerTimings(tuning.idle, tuning.hold)
	}

	session, site, err := driver.AttachOwner(ctx, targetID)
	if err != nil {
		_ = conn.Close()
		return browser.OwnerAttachReply{}, err
	}

	instance := &ownerInstance{Driver: driver, conn: conn, done: free}
	holder := &entry{
		fenced:   "owner-tab",
		ready:    make(chan struct{}),
		driver:   instance,
		embedded: true,
		sessions: map[browser.SessionID]struct{}{},
	}
	close(holder.ready)

	p.mu.Lock()
	p.counter++
	outer := browser.SessionID(fmt.Sprintf("s%d", p.counter))
	holder.sessions[outer] = struct{}{}
	p.sessions[outer] = placed{holder: holder, inner: session.ID}
	p.ownerTabs[key] = instance
	p.mu.Unlock()
	ok = true

	// The idle detach and a tab the owner closed both end here: the pool slot, the viewers and the
	// connection go with the session.
	driver.OnEmbeddedGone(func(browser.SessionID) {
		go func() {
			closing, cancel := context.WithTimeout(context.Background(), embeddedHTTPTimeout)
			defer cancel()
			_ = p.Close(closing, outer)
		}()
	})

	if ctxErr := ctx.Err(); ctxErr != nil {
		closing, cancel := context.WithTimeout(context.Background(), embeddedHTTPTimeout)
		defer cancel()
		_ = p.Close(closing, outer)
		return browser.OwnerAttachReply{}, ctxErr
	}

	session.ID = outer
	return browser.OwnerAttachReply{Session: session, Site: site}, nil
}

// ownerDriver resolves an outer id to its owner driver and the driver's own id.
func (p *Pool) ownerDriver(id browser.SessionID) (*chrome.Driver, browser.SessionID, error) {
	session, err := p.lookup(id)
	if err != nil {
		return nil, "", err
	}
	instance, ok := session.holder.driver.(*ownerInstance)
	if !ok {
		return nil, "", browser.ErrNoSuchSession
	}
	return instance.Driver, session.inner, nil
}

// DetachOwner detaches without closing the tab and forgets the session.
func (p *Pool) DetachOwner(ctx context.Context, id browser.SessionID) error {
	if _, _, err := p.ownerDriver(id); err != nil {
		return err
	}
	return p.Close(ctx, id)
}

// OwnerNavigations long-polls for suspended navigations of an owner session.
func (p *Pool) OwnerNavigations(ctx context.Context, id browser.SessionID, wait time.Duration) ([]browser.SuspendedNavigation, error) {
	driver, inner, err := p.ownerDriver(id)
	if err != nil {
		return nil, err
	}
	out, err := driver.OwnerNavigations(ctx, inner, wait)
	for i := range out {
		out[i].SessionID = id
	}
	return out, err
}

// AnswerOwnerNavigation passes the daemon's verdict on to the driver.
func (p *Pool) AnswerOwnerNavigation(ctx context.Context, id browser.SessionID, navID string, allow bool) error {
	driver, inner, err := p.ownerDriver(id)
	if err != nil {
		return err
	}
	return driver.AnswerOwnerNavigation(ctx, inner, navID, allow)
}

// AuthorizeOwnerSites extends the lease's authorized set.
func (p *Pool) AuthorizeOwnerSites(ctx context.Context, id browser.SessionID, sites []string) error {
	driver, inner, err := p.ownerDriver(id)
	if err != nil {
		return err
	}
	return driver.AuthorizeOwnerSites(ctx, inner, sites)
}

// MarkOwnerHuman refuses the session's later verbs; the detach is a separate call.
func (p *Pool) MarkOwnerHuman(ctx context.Context, id browser.SessionID) error {
	driver, inner, err := p.ownerDriver(id)
	if err != nil {
		return err
	}
	return driver.MarkOwnerHuman(ctx, inner)
}

// shutdownOwnerTabs lets go of every owner tab. Called by Shutdown with p.mu NOT held.
func (p *Pool) shutdownOwnerTabs(ctx context.Context, tabs map[string]*ownerInstance) {
	for _, instance := range tabs {
		if instance != nil {
			instance.Shutdown(ctx)
		}
	}
}

var _ browser.OwnerTabs = (*Pool)(nil)
