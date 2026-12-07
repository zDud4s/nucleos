// §spec pilar-de-browser

package chrome

import (
	"context"
	"encoding/json"
	"fmt"
	"time"

	"nucleosbrowser/browser"
	"nucleosbrowser/cdp"
)

// Service workers are the one thing a page can leave behind.
//
// A registered worker runs after its page closes, can fetch in the background, and lives IN THE
// PROFILE, so it survives the headless-headful-headless cycle. It is the only hole whose damage
// outlives the session that opened it.
//
// Two non-redundant mechanisms: refusing the script fetch (fence.Decide) stops a NEW registration;
// sweeping stops an OLD one (registered by the person in their unfenced headful window).
//
// The sweep runs at open, not at close: a crash loses close-time work, and what matters is the
// profile's state when the AGENT starts.

// sweepWindow is how long the browser is given to report the registrations it already has.
//
// ServiceWorker.enable replays existing registrations as events, so there is no completion to wait
// for, only a window. Shortening it can miss a registration but cannot open the fence against NEW
// workers (that is the refused script fetch).
const sweepWindow = 500 * time.Millisecond

// startSweep clears the profile of registered workers, in the background.
//
// Background, with Open waiting on it, rather than inside Connect: the requirement is that nothing
// NAVIGATES before the profile is clean; blocking Connect would only delay browsers that never open
// a page.
func (d *Driver) startSweep() {
	go func() {
		defer close(d.swept)
		ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
		defer cancel()
		d.sweepErr = d.sweepServiceWorkers(ctx)
	}()
}

// waitForSweep blocks until the profile is clean, and refuses if it could not be.
//
// The refusal is ErrFenceNotAttached, not a plain error: the sweep is part of the fence, and a
// browser that could not do it has somebody else's code running in the profile it navigates.
func (d *Driver) waitForSweep(ctx context.Context) error {
	select {
	case <-d.swept:
	case <-ctx.Done():
		return ctx.Err()
	}
	if d.sweepErr != nil {
		return fmt.Errorf("%w: the profile could not be swept of service workers: %v",
			browser.ErrFenceNotAttached, d.sweepErr)
	}
	return nil
}

type workerRegistration struct {
	RegistrationID string `json:"registrationId"`
	ScopeURL       string `json:"scopeURL"`
	IsDeleted      bool   `json:"isDeleted"`
}

// sweepServiceWorkers clears the profile, from a scratch page.
//
// ServiceWorker.enable does NOT exist on the browser session (real Chrome answers -32601), though a
// fake browser answers everything (gate/domains_test.go catches this). So the sweep opens a blank
// page it owns, enables the domain there, and closes it again.
//
// Asymmetry, not inconsistency: the INTERCEPTION must be on the browser session (a page-session
// Fetch never sees a worker's script fetch) and the SWEEP must be on a page session.
func (d *Driver) sweepServiceWorkers(ctx context.Context) error {
	targetID, session, err := d.createPage(ctx)
	if err != nil {
		return fmt.Errorf("opening a page to sweep from: %w", err)
	}
	defer func() {
		_, _ = d.conn.Call(ctx, cdp.BrowserSession, "Target.closeTarget", map[string]any{
			"targetId": targetID,
		})
	}()

	found := make(chan workerRegistration, 32)
	cancel := d.conn.OnEvent(func(event cdp.Event) {
		if event.Method != "ServiceWorker.workerRegistrationUpdated" {
			return
		}
		var params struct {
			Registrations []workerRegistration `json:"registrations"`
		}
		if err := json.Unmarshal(event.Params, &params); err != nil {
			return
		}
		for _, registration := range params.Registrations {
			if registration.IsDeleted || registration.ScopeURL == "" {
				continue
			}
			select {
			case found <- registration:
			default:
			}
		}
	})
	defer cancel()

	if _, err := d.conn.Call(ctx, session, "ServiceWorker.enable", nil); err != nil {
		return err
	}

	deadline := time.After(sweepWindow)
	scopes := map[string]struct{}{}
	for collecting := true; collecting; {
		select {
		case registration := <-found:
			scopes[registration.ScopeURL] = struct{}{}
		case <-deadline:
			collecting = false
		case <-ctx.Done():
			return ctx.Err()
		}
	}

	for scope := range scopes {
		if _, err := d.conn.Call(ctx, session, "ServiceWorker.unregister", map[string]any{
			"scopeURL": scope,
		}); err != nil {
			// One that will not go is a fence failure, not a warning: otherwise the browser navigates
			// with a stranger's code running in the profile and reports success.
			return fmt.Errorf("unregistering %s: %w", scope, err)
		}
		d.recordSessionRefusal("", browser.ConsequenceServiceWorker,
			"a service worker left in this profile was unregistered before the agent started")
	}
	return nil
}
