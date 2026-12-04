// §spec pilar-de-browser

package browser

import (
	"context"
	"errors"
	"fmt"

	"nucleosbrowser/profile"
)

// The wheel is the one part of this contract a single browser cannot implement.
//
// Handing it over is not a mode flag. Chrome does not switch from headless to headful while it runs,
// so the swap is a process swap: close the headless browser gracefully, start a headful one over the
// SAME --user-data-dir, at the same url. A browser.Driver is bound to a profile and a fence fixed on
// its command line, so whatever owns the profiles and the launcher does it, behind its own
// interface instead of two more methods on Driver.
//
// # Why a Driver that cannot do this is not a broken Driver
//
// The Fake implements Wheelhouse, and so does the pool. A single chrome.Driver does not, and serve
// answers 501 for it rather than pretending: Driver's verbs are the agent's surface, the wheel is
// the person's.

// ErrPersonIsDriving is returned for an agent operation on a profile a person holds.
//
// There is exactly one browser per profile and no hidden third state, so while a headful window is
// up there is nowhere for an agent session on that profile to go. The refusal is named rather than
// folded into ErrNoSuchSession because the two ask for opposite responses: a lost session is
// retried elsewhere, and this one is waited out.
var ErrPersonIsDriving = errors.New("browser: a person is driving this profile")

// ErrNoWheelToReturn is a return for a session no person is driving.
var ErrNoWheelToReturn = errors.New("browser: this session is not a person's to give back")

// ErrNotAProjectProfile refuses a handover into a throwaway.
//
// A wheel request from an ephemeral profile is always a request to ESTABLISH a session, so the
// window opens in the project's profile and not in the one that dies with the run; a throwaway would
// delete the login minutes later.
var ErrNotAProjectProfile = errors.New("browser: the wheel is only handed over into a project profile")

// WheelRequest is the núcleo saying a person accepted.
//
// Session names the agent session the request came from, so it can be closed on the way — it may
// already be gone, and that is not an error. URL and Placement are what the headful window opens,
// and both are the núcleo's: the agent chose neither the profile nor, after a redirect, the url.
type WheelRequest struct {
	Session   SessionID `json:"session,omitempty"`
	URL       string    `json:"url"`
	Placement Placement `json:"placement"`
}

// Wheel is the window, open, with a person in front of it.
//
// Displaced names the agent sessions that were closed to make room. It is reported because the
// núcleo has rows for them: a handover into a profile that already had a headless browser takes it
// down, and rows left saying "open" would be offered for handover a second time.
type Wheel struct {
	Session   SessionID   `json:"session"`
	Mode      Mode        `json:"mode"`
	URL       string      `json:"url"`
	Displaced []SessionID `json:"displaced,omitempty"`
}

// Returned is the wheel coming back, and the only thing it carries is the reason it matters.
//
// Chain is the navigation the headful window recorded while the person was driving: the destination
// and every host the login crossed on the way, in order. It is CANDIDATES and not permissions — the
// núcleo shows it and the person grants the set or nothing.
//
// Recorded under human control, which is what makes it safe to offer (confused deputy): nothing the
// agent said reaches this list, because it is what a person's own clicks produced.
type Returned struct {
	Chain []string `json:"chain"`
}

// Wheelhouse is the half of the contract that hands a session to a person, and takes it back.
type Wheelhouse interface {
	// TakeWheel closes the agent's browser and opens a headful one over the same profile.
	TakeWheel(ctx context.Context, req WheelRequest) (Wheel, error)
	// ReturnWheel closes the person's window and reports what it recorded. The graceful close is the
	// point of it: a killed browser loses the last writes to its profile, and the last write of a
	// login session is the login.
	ReturnWheel(ctx context.Context, id SessionID) (Returned, error)
}

// TakeWheel on the Fake swaps the session's mode and records the request, so everything above the
// driver can be tested without a browser.
func (f *Fake) TakeWheel(_ context.Context, req WheelRequest) (Wheel, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	if req.Placement.Profile.Kind != profile.Project {
		return Wheel{}, ErrNotAProjectProfile
	}
	f.Wheels = append(f.Wheels, req)

	var displaced []SessionID
	for id := range f.sessions {
		if id != req.Session {
			displaced = append(displaced, id)
		}
	}
	for _, id := range displaced {
		delete(f.sessions, id)
	}
	delete(f.sessions, req.Session)

	f.counter++
	session := Session{
		ID:           SessionID(fmt.Sprintf("h%d", f.counter)),
		Mode:         ModeHuman,
		RequestedURL: req.URL,
		FinalURL:     req.URL,
	}
	if f.sessions == nil {
		f.sessions = map[SessionID]Session{}
	}
	f.sessions[session.ID] = session
	f.human = session.ID
	return Wheel{
		Session:   session.ID,
		Mode:      ModeHuman,
		URL:       session.FinalURL,
		Displaced: displaced,
	}, nil
}

// ReturnWheel on the Fake hands back whatever chain a test put in Chain.
func (f *Fake) ReturnWheel(_ context.Context, id SessionID) (Returned, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.human == "" || f.human != id {
		return Returned{}, ErrNoWheelToReturn
	}
	delete(f.sessions, id)
	f.human = ""
	f.Handed = append(f.Handed, id)
	return Returned{Chain: f.Chain}, nil
}
