// §spec agente-nas-abas-do-dono

package browser

import (
	"context"
	"errors"
	"fmt"
	"time"
)

// Owner-tab attach: the agent works in a tab of the OWNER's own browser (a Chrome the owner started
// with a debugging port), not in a browser of ours. The daemon names the tab by its CDP target id;
// the sidecar attaches to that one tab and nothing else.
//
// # Wire contract (served by serve/ownertab.go; every route is POST, JSON, daemon-token authorized)
//
//	POST /owner/attach
//	    {"cdp_http":"http://127.0.0.1:9222","target_id":"<CDP target id>"}
//	 -> 200 {"session":{<Session>},"site":"<eTLD+1 of the tab's url>"}
//	 -> 400 bad cdp_http / missing field      404 target absent from /json/list or not a page
//	 -> 409 {"error":"tab_busy"} the tab already has an owner session (one attach per tab)
//	    409 the session limit is reached      501 the driver cannot attach to an owner tab
//	The returned session id routes through the ordinary session routes (/snapshot, /act, ...).
//
//	POST /owner/detach   {"session_id":"s1"} -> 204
//	    Detaches the CDP session and leaves the tab open. The ordinary /close does the same thing
//	    for an owner session: it never closes the owner's tab. Unknown id: 404.
//
//	POST /owner/navigations   {"session_id":"s1","wait_ms":25000}
//	 -> 200 [{"id":"n1","session_id":"s1","url":"https://other.example/x","site":"other.example"}]
//	    Long-poll: answers as soon as at least one cross-site top-level navigation is suspended, or
//	    with [] after wait_ms (default 0 = answer at once, capped at 60000). Each suspended
//	    navigation is returned ONCE.
//
//	POST /owner/navigation/answer   {"session_id":"s1","id":"n1","allow":true}
//	 -> 204; allow=true lets the navigation continue AND adds its site to the authorized set,
//	    allow=false fails the request (net::ERR_BLOCKED_BY_CLIENT). 404 for an unknown session or
//	    navigation id (already answered, timed out or the session is gone).
//
//	POST /owner/human   {"session_id":"s1"} -> 204
//	    Marks the tab the owner's before a detach: verbs that start afterwards answer as for a
//	    person driving (a command already in flight may complete). It does not detach; /owner/detach
//	    still works. Unknown id: 404.
//
//	POST /owner/sites  {"session_id":"s1","sites":["example.org"]} -> 204
//	    Extends the lease's authorized site set. The set starts as the tab's own eTLD+1.
//
// # What an owner session is
//
//   - Containment, not policy: there is no site list. Only top-level (main-frame) Document
//     requests are intercepted, per target (Fetch.enable on the tab's session, never browser
//     wide). A request to a site outside the authorized set is paused and held until the daemon
//     answers; sub-resources, iframes and the page's own requests are never touched. A redirect
//     is another request and is judged on its own. A navigation that is neither answered nor
//     awaited (no daemon poll within [OwnerNavigationHold]) is denied.
//   - Refused at the connection, before the command is written: Target.createTarget, Storage.*,
//     Network.getCookies and Network.getAllCookies. Other targets are never attached: an
//     out-of-process iframe of the tab is therefore not reachable (documented limitation).
//   - The upload verb is refused (ConsequenceNotApplicable); there is no script verb.
//   - After [OwnerIdleTimeout] without a verb the CDP session is detached by the sidecar, the tab
//     stays open, and the session id then answers 404 (no such session). The daemon learns of it
//     from the 404 on its next call.
type OwnerAttachRequest struct {
	CDPHTTP  string `json:"cdp_http"`
	TargetID string `json:"target_id"`
}

// OwnerAttachReply is the answer to an owner attach: the session and the site the lease starts
// with.
type OwnerAttachReply struct {
	Session Session `json:"session"`
	Site    string  `json:"site"`
}

// SuspendedNavigation is one cross-site top-level navigation the fence is holding for the daemon.
type SuspendedNavigation struct {
	ID        string    `json:"id"`
	SessionID SessionID `json:"session_id"`
	URL       string    `json:"url"`
	Site      string    `json:"site"`
}

// OwnerNavigationsRequest long-polls for suspended navigations.
type OwnerNavigationsRequest struct {
	SessionID SessionID `json:"session_id"`
	WaitMS    int       `json:"wait_ms"`
}

// OwnerAnswerRequest is the daemon's verdict on one suspended navigation.
type OwnerAnswerRequest struct {
	SessionID SessionID `json:"session_id"`
	ID        string    `json:"id"`
	Allow     bool      `json:"allow"`
}

// OwnerSitesRequest extends a lease's authorized site set.
type OwnerSitesRequest struct {
	SessionID SessionID `json:"session_id"`
	Sites     []string  `json:"sites"`
}

// OwnerIdleTimeout is how long an owner session may go without a verb before the sidecar detaches
// from the tab. A constant rather than a setting: the daemon's lease is the long-lived thing, and
// the attach is cheap to redo.
const OwnerIdleTimeout = 30 * time.Second

// OwnerNavigationHold is how long a suspended navigation waits for the daemon before it is denied.
// A page left waiting forever is a hung tab in the owner's own browser.
const OwnerNavigationHold = 2 * time.Minute

// MaxOwnerWait caps a long-poll so a stuck request cannot outlive the daemon's HTTP client.
const MaxOwnerWait = 60 * time.Second

var (
	// ErrTabBusy means the tab already has an owner session: one attach per tab.
	ErrTabBusy = errors.New("browser: the tab already has an owner session")
	// ErrNotOwnerSession means an owner-only route named a session that is not an owner tab's.
	ErrNotOwnerSession = errors.New("browser: the session is not an owner tab")
	// ErrNoSuchNavigation means the navigation id is unknown: already answered, timed out, or its
	// session is gone.
	ErrNoSuchNavigation = errors.New("browser: no such suspended navigation")
)

// OwnerTabs is the optional half of a driver that can attach to a tab of the owner's browser. A
// driver that cannot does not implement it, and the routes answer 501.
type OwnerTabs interface {
	// AttachOwner attaches to one tab, validated against the browser's /json/list.
	AttachOwner(ctx context.Context, req OwnerAttachRequest) (OwnerAttachReply, error)
	// DetachOwner detaches without closing the tab and forgets the session.
	DetachOwner(ctx context.Context, id SessionID) error
	// OwnerNavigations returns the navigations suspended since the last call, waiting up to wait
	// for the first one.
	OwnerNavigations(ctx context.Context, id SessionID, wait time.Duration) ([]SuspendedNavigation, error)
	// AnswerOwnerNavigation lets one suspended navigation through (adding its site to the
	// authorized set) or fails it.
	AnswerOwnerNavigation(ctx context.Context, id SessionID, navID string, allow bool) error
	// AuthorizeOwnerSites adds sites (eTLD+1) to the lease's authorized set.
	AuthorizeOwnerSites(ctx context.Context, id SessionID, sites []string) error
	// MarkOwnerHuman refuses every verb that starts after it with ErrPersonIsDriving, without
	// detaching: the daemon marks the tab human first, then detaches (spec §3 "Pausa").
	MarkOwnerHuman(ctx context.Context, id SessionID) error
}

// MarkOwnerHuman on the Fake records the id.
func (f *Fake) MarkOwnerHuman(_ context.Context, id SessionID) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.OwnerHuman = append(f.OwnerHuman, id)
	return f.ownerSessionErr(id)
}

// Fake support. The fields are recording slices and error switches, as in embedded.go.

// AttachOwner on the Fake records the request and mints a session.
func (f *Fake) AttachOwner(_ context.Context, req OwnerAttachRequest) (OwnerAttachReply, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.OwnerAttached = append(f.OwnerAttached, req)
	if f.OwnerErr != nil {
		return OwnerAttachReply{}, f.OwnerErr
	}
	f.counter++
	session := Session{ID: SessionID(fmt.Sprintf("s%d", f.counter)), Mode: ModeAgent}
	if f.sessions == nil {
		f.sessions = map[SessionID]Session{}
	}
	f.sessions[session.ID] = session
	return OwnerAttachReply{Session: session, Site: f.OwnerSite}, nil
}

// DetachOwner on the Fake records the id.
func (f *Fake) DetachOwner(_ context.Context, id SessionID) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.OwnerDetached = append(f.OwnerDetached, id)
	return f.ownerSessionErr(id)
}

// OwnerNavigations on the Fake returns the queue it was given.
func (f *Fake) OwnerNavigations(_ context.Context, id SessionID, wait time.Duration) ([]SuspendedNavigation, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.OwnerPolled = append(f.OwnerPolled, wait)
	if err := f.ownerSessionErr(id); err != nil {
		return nil, err
	}
	out := append([]SuspendedNavigation{}, f.OwnerSuspended...)
	f.OwnerSuspended = nil
	return out, nil
}

// AnswerOwnerNavigation on the Fake records the verdict.
func (f *Fake) AnswerOwnerNavigation(_ context.Context, id SessionID, navID string, allow bool) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.OwnerAnswered = append(f.OwnerAnswered, OwnerAnswerRequest{SessionID: id, ID: navID, Allow: allow})
	return f.ownerSessionErr(id)
}

// AuthorizeOwnerSites on the Fake records the sites.
func (f *Fake) AuthorizeOwnerSites(_ context.Context, id SessionID, sites []string) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.OwnerSites = append(f.OwnerSites, OwnerSitesRequest{SessionID: id, Sites: sites})
	return f.ownerSessionErr(id)
}

// ownerSessionErr is OwnerErr, else ErrNoSuchSession for an unknown id. Called with f.mu held.
func (f *Fake) ownerSessionErr(id SessionID) error {
	if f.OwnerErr != nil {
		return f.OwnerErr
	}
	if _, ok := f.sessions[id]; !ok {
		return ErrNoSuchSession
	}
	return nil
}
