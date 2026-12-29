// §spec pilar-de-browser

// Package pool keeps one browser per profile, and routes each session to the right one.
//
// The núcleo asks for a session on a URL and expects its profile to be honoured; a chrome.Driver is
// already bound to a profile (--user-data-dir fixed on the command line, fence policy at Connect).
// This package stands between them and is the only thing that knows more than one browser exists.
//
// # One browser per profile, and never two
//
// Two Chromes over the same --user-data-dir do not both run: the second hands off to the first and
// exits, so the caller ends up driving a browser it did not configure and whose fence it cannot
// vouch for (launch.ErrInheritedInstance). Every launch is therefore serialised per profile, and a
// second Open for a profile that is still starting waits for the first rather than racing it.
//
// # What it does not do
//
// It does not decide anything. Which profile, and what that profile admits, arrive in the request
// from the núcleo; the pool only refuses a request it cannot carry out honestly (a profile it may not
// create, a site list that disagrees with a live browser's, one session too many).
package pool

import (
	"context"
	"errors"
	"fmt"
	"net/http"
	"sort"
	"strconv"
	"strings"
	"sync"
	"time"

	"nucleosbrowser/browser"
	"nucleosbrowser/fence"
	"nucleosbrowser/profile"
)

const (
	// discardWithin bounds how long an ephemeral profile's directory is chased. Nothing waits on it
	// (release runs after the caller has its answer), but it must not wait for ever: a directory held
	// open for ever is a different fault.
	discardWithin = 5 * time.Second
	// discardRetry is the gap between attempts: a handful of processes finishing their exit.
	discardRetry = 100 * time.Millisecond
)

// Instance is one running browser: a driver, plus the ability to be shut down gracefully.
//
// Shutdown is separate from browser.Driver.Close (which ends a session) because the difference was
// measured: after a graceful browser close everything in the profile survives, after a kill a write
// from seconds earlier comes back empty. Losing the profile's last write is losing a login.
type Instance interface {
	browser.Driver
	Shutdown(ctx context.Context)
}

// Launcher starts a browser over a prepared profile directory. The seam that keeps this package
// testable without Chrome.
//
// Separate methods and not one with a mode argument: Launch takes a fence policy and refuses to
// build a command line without a proxy, LaunchHuman takes none and must not have one. A single
// Launch(mode) would have a policy parameter ignored half the time, which is how a fence goes
// missing without anybody deleting it.
type Launcher interface {
	Launch(ctx context.Context, dir string, policy fence.Policy) (Instance, error)
	// LaunchHuman starts a headful browser with no fence, for the handover.
	LaunchHuman(ctx context.Context, dir string) (Instance, error)
	// LaunchVisible starts the agent's browser headful but fenced: same policy as Launch, with a
	// window. Visibility changes the command line, and a boolean on Launch is easy to forget to thread.
	LaunchVisible(ctx context.Context, dir string, policy fence.Policy) (Instance, error)
	Name() string
}

// ErrTooManySessions is the session ceiling; it lives in `browser` (see the comment there) and is
// aliased here so this package reads as the thing that enforces it.
var ErrTooManySessions = browser.ErrTooManySessions

// ErrPolicyChanged means the núcleo sent a site list that differs from the one the live browser for
// that profile was launched with.
//
// It is refused rather than applied. A fence policy is fixed at Connect and read by both the CDP
// interception and the proxy; swapping it under live pages would change what is allowed halfway
// through loading a document, and the decision must precede the execution. Once the profile goes
// idle the pool relaunches on the new list by itself.
var ErrPolicyChanged = errors.New("pool: the site list changed while a session on this profile was open")

// ErrForgotten means the profile was forgotten (or the pool shut down) while an open on it was still
// in flight. The open closes what it started and reports this; nothing is left registered.
var ErrForgotten = errors.New("pool: the profile was forgotten while a session was opening on it")

// Pool routes sessions to browsers. Its zero value is not usable; see New.
type Pool struct {
	launcher Launcher
	store    profile.Store
	limits   profile.Limits
	max      int

	mu       sync.Mutex
	running  map[profile.Ref]*entry
	sessions map[browser.SessionID]placed
	counter  int
	// pending counts opens admitted but not yet producing a session. Without it two concurrent opens
	// both pass a limit of one.
	pending int
	// watchers are the open Watch calls, so a session that ends can end its viewers (watch.go).
	watchers map[browser.SessionID]map[*viewer]struct{}
	// panelListeners are the open PanelEvents calls, ended the same way (panel.go).
	panelListeners map[browser.SessionID]map[*panelListener]struct{}
	// embeddedProjects are the person's WebView2 projects this pool fences (embedded.go).
	embeddedProjects map[string]*embeddedProject
	// embeddedHTTP is the client for the DevTools HTTP endpoint; nil takes the default (a test seam).
	embeddedHTTP *http.Client
	// ownerTabs holds the attached owner tabs by "<cdp_http>|<target_id>": one attach per tab
	// (ownertab.go). A nil value is an attach in flight.
	ownerTabs map[string]*ownerInstance
	// ownerTune shortens the owner-tab timings; nil takes the package defaults (a test seam).
	ownerTune *ownerTuning
}

// placed is one session: the browser it lives in, and the id THAT browser knows it by.
//
// A driver numbers its sessions from one, so with two profiles open a map keyed by the driver's id
// would have two sessions claiming one key. Callers get an id minted here; each driver keeps
// hearing its own.
type placed struct {
	holder *entry
	inner  browser.SessionID
}

// entry is one browser, or one that is still starting.
//
// ready is closed when the launch finishes, successfully or not. A second caller for the same profile
// waits on it instead of launching in parallel (see the package comment).
type entry struct {
	ref profile.Ref
	// fenced is the whole placement reduced to one comparable string: the sites this browser admits
	// AND the ones it may submit a form to. A write grant withdrawn while a browser is up changes no
	// origin, so the readable list alone would match and the pool would hand back a browser still
	// fenced by the revoked permission.
	fenced string
	ready  chan struct{}
	driver Instance
	err    error
	// human marks the browser a person is driving. A property of the BROWSER, not the session: one
	// process per profile, and while it is the headful one an agent session has nowhere to be put.
	human bool
	// person marks a browser whose one session a person is driving with the fence lifted. Like human
	// it belongs to the BROWSER, and it is read and written under Pool.mu.
	person bool
	// visible marks a browser launched headful by LaunchVisible. A property of the BROWSER, like
	// human: a visible browser is exclusive on its profile, so a session wanting the other
	// visibility is refused while any session is open and relaunches the browser once none is.
	visible bool
	// embedded marks the entry standing for a person's WebView2 (embedded.go). It is never in
	// p.running and has no profile directory: release must not retire it, discard anything or shut
	// the browser down, because the browser is not ours.
	embedded bool

	sessions map[browser.SessionID]struct{}
	// opening counts Opens that acquired this browser and have not registered a session on it yet.
	// A browser with opens in flight is busy: without it the last registered session closing would
	// retire the browser under a navigation. Read and written under Pool.mu.
	opening int
}

// New builds a pool. maxSessions is the max_sessions setting; limits are the profile ceilings.
func New(launcher Launcher, store profile.Store, limits profile.Limits, maxSessions int) *Pool {
	if maxSessions < 1 {
		maxSessions = 1
	}
	p := &Pool{
		launcher: launcher,
		store:    store,
		limits:   limits,
		max:      maxSessions,
		running:  map[profile.Ref]*entry{},
		sessions: map[browser.SessionID]placed{},
	}
	// Admit sweeps ephemeral profiles to make room, and must not take one a browser here is using.
	// Called without p.mu held (Admit runs from start/startHuman, outside the lock).
	p.store.InUse = func(name string) bool {
		p.mu.Lock()
		defer p.mu.Unlock()
		for ref := range p.running {
			if ref.Name() == name {
				return true
			}
		}
		return false
	}
	return p
}

// Name reports the driver behind the pool, because that is what a health readout means by "driver".
func (p *Pool) Name() string { return p.launcher.Name() }

// Open places a session in the profile the núcleo chose.
func (p *Pool) Open(ctx context.Context, req browser.OpenRequest) (browser.Session, error) {
	policy, err := Policy(req.Placement)
	if err != nil {
		return browser.Session{}, err
	}

	if err := p.reserve(); err != nil {
		return browser.Session{}, err
	}
	// Held for the whole open, navigation included, and given back once the session is registered
	// and counted in its own right.
	defer p.unreserve()

	holder, err := p.acquire(ctx, req.Placement, policy, req.Placement.Visible)
	if err != nil {
		return browser.Session{}, err
	}

	// Outside every lock. A navigation takes seconds, and holding the pool's mutex across one would
	// stall every snapshot and every act on every other session.
	session, err := holder.driver.Open(ctx, req)
	if err != nil {
		p.finishOpening(holder)
		p.release(ctx, holder, "")
		return browser.Session{}, err
	}

	p.mu.Lock()
	holder.opening--
	if p.running[holder.ref] != holder {
		// Forgotten (or shut down) while this navigation was in flight: Forget already took the
		// entry out of the map and stopped the browser, so a session registered now would point at
		// a dead driver and an entry nobody owns. The forget wins.
		p.mu.Unlock()
		_ = holder.driver.Close(ctx, session.ID)
		return browser.Session{}, fmt.Errorf("%w: %s", ErrForgotten, req.Placement.Profile)
	}
	if session.Closed {
		// A refused open: the driver already closed it, so nothing is registered. The answer still
		// gets an id of our own, since the driver's could collide with another browser's.
		p.counter++
		session.ID = browser.SessionID(fmt.Sprintf("s%d", p.counter))
		p.mu.Unlock()
		p.release(ctx, holder, "")
		return session, nil
	}
	if holder.person {
		// A person took the browser while this navigation was in flight, and the fence is down for
		// as long as they drive: this session must not exist.
		p.mu.Unlock()
		_ = holder.driver.Close(ctx, session.ID)
		p.release(ctx, holder, "")
		return browser.Session{}, fmt.Errorf("%w: %s", browser.ErrPersonIsDriving, req.Placement.Profile)
	}
	p.counter++
	outer := browser.SessionID(fmt.Sprintf("s%d", p.counter))
	holder.sessions[outer] = struct{}{}
	p.sessions[outer] = placed{holder: holder, inner: session.ID}
	p.mu.Unlock()

	session.ID = outer
	return session, nil
}

func (p *Pool) Snapshot(ctx context.Context, id browser.SessionID, req browser.SnapshotRequest) (browser.Snapshot, error) {
	session, err := p.lookup(id)
	if err != nil {
		return browser.Snapshot{}, err
	}
	snapshot, err := session.holder.driver.Snapshot(ctx, session.inner, req)
	if err != nil {
		return browser.Snapshot{}, err
	}
	snapshot.SessionID = id
	return snapshot, nil
}

func (p *Pool) Act(ctx context.Context, id browser.SessionID, action browser.Action) (browser.ActResult, error) {
	session, err := p.lookup(id)
	if err != nil {
		return browser.ActResult{}, err
	}
	return session.holder.driver.Act(ctx, session.inner, action)
}

func (p *Pool) Screenshot(ctx context.Context, id browser.SessionID) ([]byte, error) {
	session, err := p.lookup(id)
	if err != nil {
		return nil, err
	}
	return session.holder.driver.Screenshot(ctx, session.inner)
}

func (p *Pool) Look(ctx context.Context, id browser.SessionID) (browser.LookResult, error) {
	session, err := p.lookup(id)
	if err != nil {
		return browser.LookResult{}, err
	}
	return session.holder.driver.Look(ctx, session.inner)
}

func (p *Pool) Handoff(ctx context.Context, id browser.SessionID, reason string) (browser.HandoffTicket, error) {
	session, err := p.lookup(id)
	if err != nil {
		return browser.HandoffTicket{}, err
	}
	// The viewer is NOT ended: a handoff keeps the same browser on the same page, so what it watches
	// is still there.
	ticket, err := session.holder.driver.Handoff(ctx, session.inner, reason)
	if err != nil {
		return browser.HandoffTicket{}, err
	}
	ticket.SessionID = id
	return ticket, nil
}

// Close ends a session, and takes the browser and the profile with it when it was the last one.
func (p *Pool) Close(ctx context.Context, id browser.SessionID) error {
	session, err := p.lookup(id)
	if err != nil {
		return err
	}
	p.endWatchers(browser.EndClosed, id)
	p.endPanelListeners(browser.PanelSessionClosed, id)
	closeErr := session.holder.driver.Close(ctx, session.inner)
	// A session closed while a person held it (core gives up on them) must not leave the profile
	// marked, or every later open would be refused.
	p.mu.Lock()
	session.holder.person = false
	p.mu.Unlock()
	p.release(ctx, session.holder, id)
	return closeErr
}

// Shutdown stops every browser and discards every ephemeral profile.
//
// Not optional: the process the launcher spawned is not the browser (measured). Without this the
// sidecar exits, Chrome keeps running with our argv, the profile stays locked, and the next launch
// silently inherits it.
func (p *Pool) Shutdown(ctx context.Context) {
	p.mu.Lock()
	holders := make([]*entry, 0, len(p.running))
	for _, holder := range p.running {
		holders = append(holders, holder)
	}
	gone := make([]browser.SessionID, 0, len(p.sessions))
	for id := range p.sessions {
		gone = append(gone, id)
	}
	p.running = map[profile.Ref]*entry{}
	p.sessions = map[browser.SessionID]placed{}
	embeddedGone := p.embeddedProjects
	p.embeddedProjects = nil
	ownerGone := p.ownerTabs
	p.ownerTabs = nil
	p.mu.Unlock()
	p.shutdownOwnerTabs(ctx, ownerGone)

	p.endWatchers(browser.EndGone, gone...)
	p.endPanelListeners(browser.PanelSessionClosed, gone...)
	for _, holder := range holders {
		<-holder.ready
		if holder.driver != nil {
			holder.driver.Shutdown(ctx)
		}
		p.discard(holder.ref)
	}
	for _, project := range embeddedGone {
		project.shutdown()
	}
}

// finishOpening gives back the hold acquire took on a browser, for an Open that produced no session.
func (p *Pool) finishOpening(holder *entry) {
	p.mu.Lock()
	holder.opening--
	p.mu.Unlock()
}

// reserve takes one of the session slots, or refuses.
func (p *Pool) reserve() error {
	p.mu.Lock()
	defer p.mu.Unlock()
	live := len(p.sessions) + p.pending
	if live >= p.max {
		return fmt.Errorf("%w: %d of %d", ErrTooManySessions, live, p.max)
	}
	p.pending++
	return nil
}

func (p *Pool) unreserve() {
	p.mu.Lock()
	p.pending--
	p.mu.Unlock()
}

// acquire returns the browser for a placement, launching it if it is not already up.
func (p *Pool) acquire(ctx context.Context, placement browser.Placement, policy fence.Policy, visible bool) (*entry, error) {
	fingerprint := fingerprintOf(placement)

	for {
		p.mu.Lock()
		existing, running := p.running[placement.Profile]
		if !running {
			starting := &entry{
				ref:      placement.Profile,
				fenced:   fingerprint,
				visible:  visible,
				ready:    make(chan struct{}),
				sessions: map[browser.SessionID]struct{}{},
				opening:  1,
			}
			p.running[placement.Profile] = starting
			p.mu.Unlock()
			p.start(ctx, starting, policy)
			<-starting.ready
			if starting.err != nil {
				return nil, starting.err
			}
			return starting, nil
		}
		p.mu.Unlock()

		<-existing.ready
		if existing.err != nil {
			// The launch that owns this entry failed and has already removed it. Go round again
			// rather than reporting somebody else's failure as this caller's.
			continue
		}
		p.mu.Lock()
		if p.running[placement.Profile] != existing {
			// Retired between its launch finishing and this check; it is shut down or going to be.
			p.mu.Unlock()
			continue
		}
		personDriving := existing.person
		p.mu.Unlock()
		if existing.human || personDriving {
			// While a person is driving this profile, the agent gets no browser in it. Refused rather
			// than queued or relaunched: relaunching would take the window out from under someone
			// mid-login, and queueing would hold an HTTP request open for an unbounded time.
			return nil, fmt.Errorf("%w: %s", browser.ErrPersonIsDriving, placement.Profile)
		}
		if existing.visible != visible {
			// Same shape as the fingerprint relaunch below: refuse under a live page, otherwise
			// stop the idle browser and go round to launch one in the requested visibility.
			p.mu.Lock()
			if len(existing.sessions) > 0 || existing.opening > 0 {
				p.mu.Unlock()
				return nil, fmt.Errorf("%w: %s", browser.ErrVisibilityConflict, placement.Profile)
			}
			if p.running[placement.Profile] == existing {
				delete(p.running, placement.Profile)
			}
			p.mu.Unlock()
			existing.driver.Shutdown(ctx)
			continue
		}
		if existing.fenced == fingerprint {
			// Take the hold in the same critical section that confirms the browser is still the
			// profile's, so a release cannot retire it between this check and the Open.
			p.mu.Lock()
			if p.running[placement.Profile] != existing {
				p.mu.Unlock()
				continue
			}
			existing.opening++
			p.mu.Unlock()
			return existing, nil
		}

		// The list changed. If nothing is open on this profile the pool can honour it by relaunching;
		// otherwise it refuses, because a policy swap under a live page is a fence that changes its
		// mind mid-document.
		p.mu.Lock()
		if len(existing.sessions) > 0 || existing.opening > 0 {
			p.mu.Unlock()
			return nil, fmt.Errorf("%w: %s", ErrPolicyChanged, placement.Profile)
		}
		delete(p.running, placement.Profile)
		p.mu.Unlock()
		existing.driver.Shutdown(ctx)
	}
}

// start launches into an entry that is already published, so a concurrent Open for the same profile
// finds it and waits instead of starting a second browser over the same directory.
func (p *Pool) start(ctx context.Context, holder *entry, policy fence.Policy) {
	defer close(holder.ready)

	fail := func(err error) {
		holder.err = err
		p.mu.Lock()
		// Only if it is still ours: a Shutdown may have taken the map out from under us.
		if p.running[holder.ref] == holder {
			delete(p.running, holder.ref)
		}
		p.mu.Unlock()
	}

	if err := p.store.Admit(holder.ref, p.limits); err != nil {
		fail(err)
		return
	}
	dir, err := p.store.Prepare(holder.ref)
	if err != nil {
		fail(err)
		return
	}
	var driver Instance
	if holder.visible {
		driver, err = p.launcher.LaunchVisible(ctx, dir, policy)
	} else {
		driver, err = p.launcher.Launch(ctx, dir, policy)
	}
	if err != nil {
		// A launch that failed may still have left a directory behind; an ephemeral one is rubbish
		// from this moment and nothing else will ever come back for it.
		p.discard(holder.ref)
		fail(err)
		return
	}
	holder.driver = driver
}

// release drops a session and, when it was the last one, the browser and the profile with it.
//
// Shutting down an idle browser rather than keeping it warm costs a relaunch on the next session and
// buys: the graceful close that flushes the profile to disk, the hundreds of megabytes of memory,
// and (on Windows especially) a directory nothing holds open when an ephemeral profile is deleted.
func (p *Pool) release(ctx context.Context, holder *entry, id browser.SessionID) {
	p.mu.Lock()
	if id != "" {
		delete(holder.sessions, id)
		delete(p.sessions, id)
	}
	if holder.embedded {
		// Nothing to retire: the person's browser outlives every session of ours.
		p.mu.Unlock()
		return
	}
	// Retire it only if it is idle AND still the browser this profile points at. If it is not, a
	// Shutdown or a relaunch already took it out of the map and has already stopped it — stopping it
	// again here would be the second close of a browser somebody else is responsible for.
	retire := len(holder.sessions) == 0 && holder.opening == 0 && p.running[holder.ref] == holder
	if retire {
		delete(p.running, holder.ref)
	}
	p.mu.Unlock()

	if !retire {
		return
	}
	holder.driver.Shutdown(ctx)
	p.discard(holder.ref)
}

// discard removes an ephemeral profile from disk. A project profile is left alone by
// profile.Store.Discard itself, which is where that refusal belongs.
//
// # Why it chases instead of asking once
//
// The removal RACES the browser's own death. Stop() issues `taskkill /T /F` and then waits on the
// launcher's pid, which is not the browser: renderers it just killed can still be exiting, holding
// handles into the profile directory, when RemoveAll walks it. On Windows an open handle makes a
// file undeletable. MEASURED: the "directory is gone the instant the last session closes" assertion
// fails intermittently and passes in isolation, the shape of a race. The window is short, so this
// asks again, bounded because a profile held open FOREVER is a different fault and must not hang.
//
// The final failure is swallowed on purpose: this package has nowhere to report to, and
// Store.SweepEphemeral takes the leftovers at the next start. A backstop, not a fix.
func (p *Pool) discard(ref profile.Ref) {
	if ref.Persistent() {
		return
	}
	_ = chase(func() error { return p.store.Discard(ref) }, discardWithin, discardRetry)
}

// chase repeats an attempt until it succeeds or the window closes, and hands back the last error.
//
// A free function taking the attempt, because profile.Store is a concrete type over a real
// directory and cannot be made to fail on demand. It always attempts at least once, even when the
// window is zero or negative.
func chase(attempt func() error, within, gap time.Duration) error {
	deadline := time.Now().Add(within)
	for {
		err := attempt()
		if err == nil || !time.Now().Before(deadline) {
			return err
		}
		time.Sleep(gap)
	}
}

func (p *Pool) lookup(id browser.SessionID) (placed, error) {
	p.mu.Lock()
	defer p.mu.Unlock()
	session, ok := p.sessions[id]
	if !ok {
		return placed{}, browser.ErrNoSuchSession
	}
	return session, nil
}

// fingerprintOf reduces a placement's two lists to something comparable.
//
// Normalised and sorted, so a different send order does not look like a different policy and tear
// down a working browser. Entries that normalise to nothing are dropped for the same reason
// fence.Policy rejects them.
//
// BOTH lists, kept apart by the separator rather than merged: reading two sites and writing to
// neither must not fingerprint like reading one and writing to the other.
func fingerprintOf(placement browser.Placement) string {
	return normalisedList(placement.Origins) + " | " + normalisedList(placement.Writable) +
		" | " + sortedStrings(placement.LocalOrigins) + " | " + sortedInts(placement.ForbiddenPorts)
}

func sortedStrings(values []string) string {
	sorted := append([]string(nil), values...)
	sort.Strings(sorted)
	return strings.Join(sorted, " ")
}

func sortedInts(values []int) string {
	sorted := append([]int(nil), values...)
	sort.Ints(sorted)
	parts := make([]string, len(sorted))
	for i, value := range sorted {
		parts[i] = strconv.Itoa(value)
	}
	return strings.Join(parts, " ")
}

func normalisedList(origins []string) string {
	normalised := make([]string, 0, len(origins))
	for _, origin := range origins {
		if entry := fence.NormaliseEntry(origin); entry != "" {
			normalised = append(normalised, entry)
		}
	}
	sort.Strings(normalised)
	return strings.Join(normalised, " ")
}
