// §spec pilar-de-browser

package chrome

import (
	"context"
	"encoding/json"
	"strings"
	"time"

	"nucleosbrowser/browser"
	"nucleosbrowser/cdp"
	"nucleosbrowser/fence"
)

// fenceCallTimeout bounds every answer to a paused request.
//
// It is generous because being late is bounded and giving up is not: a paused request that never
// gets an answer wedges the renderer, which looks exactly like a page the fence blocked.
const fenceCallTimeout = 20 * time.Second

// fetchPaused is Fetch.requestPaused. The response fields are pointers and empty strings because
// their ABSENCE is the signal: a paused request with no responseStatusCode is at the request stage,
// where the method rule applies; one with a status code is at the response stage, where the download
// rule and the CSP do.
type fetchPaused struct {
	RequestID string `json:"requestId"`
	Request   struct {
		URL     string            `json:"url"`
		Method  string            `json:"method"`
		Headers map[string]string `json:"headers"`
	} `json:"request"`
	FrameID             string         `json:"frameId"`
	ResourceType        string         `json:"resourceType"`
	ResponseErrorReason string         `json:"responseErrorReason"`
	ResponseStatusCode  *int           `json:"responseStatusCode"`
	ResponseHeaders     []fence.Header `json:"responseHeaders"`
}

func (p fetchPaused) atResponseStage() bool {
	return p.ResponseStatusCode != nil || p.ResponseErrorReason != ""
}

// onFetchPaused is the fence.
//
// Every path through this function answers the request: the single invariant the file is arranged
// around, and why continueRequest and continueResponse fall back to failRequest. See [answerOrFail].
func (d *Driver) onFetchPaused(event cdp.Event) {
	if event.Method != "Fetch.requestPaused" {
		return
	}
	var paused fetchPaused
	if err := json.Unmarshal(event.Params, &paused); err != nil || paused.RequestID == "" {
		// Without a requestId there is no handle to answer with; the renderer waits out its own
		// timeout. The only way a request goes unanswered, and it needs unparseable input.
		return
	}

	// An owner tab has no site list to apply: its only fence is the top-level navigation hold.
	if d.owner != nil {
		d.ownerPaused(event.Session, paused)
		return
	}

	ctx, cancel := context.WithTimeout(context.Background(), fenceCallTimeout)
	defer cancel()

	if paused.atResponseStage() {
		d.answerResponse(ctx, event.Session, paused)
		return
	}
	d.answerRequest(ctx, event.Session, paused)
}

func (d *Driver) answerRequest(ctx context.Context, on cdp.SessionID, paused fetchPaused) {
	// A person is driving: the fence is lifted for them. The request is continued bare — no response
	// stage, so no CSP — and a main-frame document is written down, because where the person went is
	// what a grant is read from. The state is read without the gate; see Driver.person.
	if state := d.person.Load(); state != nil {
		if isDocumentType(paused.ResourceType) && paused.FrameID == state.frame {
			state.recorder.record(paused.Request.URL)
		}
		d.answerOrFail(ctx, on, paused.RequestID, "Fetch.continueRequest", map[string]any{"requestId": paused.RequestID})
		return
	}
	// A detached embedded tab is the person's: its main-frame documents are written down before the
	// fence decides, so a refused host still lands in the chain.
	d.recordDetachedDocument(paused)
	request := fence.Request{
		Method:       paused.Request.Method,
		URL:          paused.Request.URL,
		ResourceType: paused.ResourceType,
		Headers:      paused.Request.Headers,
	}

	// The write rule's fifth condition, the only one about an instant rather than configuration: was
	// this submission caused by an act? Looked up before the decision and CONSUMED after it, so a
	// POST refused for something else does not also burn the window the act opened.
	//
	// NeedsWriteWindow rather than a method check here, so this side cannot drift from the side that
	// judges (Decide would refuse a write rule request that arrives with Armed unfilled).
	var owner *session
	var window *writeWindow
	if fence.NeedsWriteWindow(request) {
		owner, window = d.armedWrite(paused.FrameID, fence.WriteOriginOf(request.URL))
		if window != nil {
			request.Armed = window.origin
		}
	}

	verdict := fence.Decide(d.policy, request)
	if !verdict.Allow {
		d.recordRefusal(on, verdict)
		d.failRequest(ctx, on, paused.RequestID)
		return
	}
	if window != nil {
		// Only now: what is written down is what LEFT; the record of what an agent did as the person
		// must not contain submissions the fence stopped.
		d.takeWrite(owner, window, request.Method, request.URL)
	}

	params := map[string]any{"requestId": paused.RequestID}
	if wantsResponseStage(paused.ResourceType) {
		// Ask for the second pause only where it buys something: a document (CSP) or "Other" (how
		// Chrome classifies the fetch behind a download). Assets go through in one hop.
		params["interceptResponse"] = true
	}
	d.answerOrFail(ctx, on, paused.RequestID, "Fetch.continueRequest", params)
}

func (d *Driver) answerResponse(ctx context.Context, session cdp.SessionID, paused fetchPaused) {
	// A response already paused when the person's turn began, or one the person's own request raced
	// with: plain continue, no verdict and no CSP, the same lifting as the request stage.
	if d.person.Load() != nil {
		d.answerOrFail(ctx, session, paused.RequestID, "Fetch.continueResponse", map[string]any{"requestId": paused.RequestID})
		return
	}
	verdict := fence.DecideResponse(d.policy, fence.Response{
		URL:          paused.Request.URL,
		ResourceType: paused.ResourceType,
		Headers:      fence.HeadersFrom(paused.ResponseHeaders),
	})
	if !verdict.Allow {
		d.recordRefusal(session, verdict)
		d.failRequest(ctx, session, paused.RequestID)
		return
	}

	// Before the CSP branch and on a condition of its own, because the two ask different questions:
	// the header goes on a document that has not got one yet, and the status is worth keeping from
	// EVERY document response — including one already carrying the fence, which is the same page
	// coming through a second time.
	if isDocumentType(paused.ResourceType) && paused.ResponseStatusCode != nil {
		d.recordStatus(paused.FrameID, *paused.ResponseStatusCode)
	}

	params := map[string]any{"requestId": paused.RequestID}
	if isDocumentType(paused.ResourceType) && !fence.CarriesFence(paused.ResponseHeaders) && paused.ResponseStatusCode != nil {
		// The CSP goes on every document, in a frame or not (an iframe is a document that is not top
		// level).
		//
		// Both fields together or neither, MEASURED: continueResponse answers "Cannot override only
		// status or headers, both should be provided". Sending only one rejects the call, which falls
		// through to failRequest and looks exactly like the fence working.
		params["responseCode"] = *paused.ResponseStatusCode
		params["responseHeaders"] = fence.InjectCSP(paused.ResponseHeaders)
	}
	d.answerOrFail(ctx, session, paused.RequestID, "Fetch.continueResponse", params)
}

// answerOrFail sends an answer and, if the browser refuses it, falls back to failing the request.
//
// The fallback is the point. continueResponse can be rejected for reasons unrelated to policy (a
// torn-down request, a renamed parameter); returning would leave the request paused, which means a
// stuck renderer, not "blocked", and a "page did not load" test would pass for the wrong reason (§11).
func (d *Driver) answerOrFail(ctx context.Context, session cdp.SessionID, requestID, method string, params map[string]any) {
	if _, err := d.conn.Call(ctx, session, method, params); err == nil {
		return
	}
	d.failRequest(ctx, session, requestID)
}

func (d *Driver) failRequest(ctx context.Context, session cdp.SessionID, requestID string) {
	_, _ = d.conn.Call(ctx, session, "Fetch.failRequest", map[string]any{
		"requestId": requestID,
		// BlockedByClient is what an extension-blocked request looks like, so pages that handle
		// being blocked at all handle this. The alternative, Aborted, is indistinguishable from a
		// user navigating away.
		"errorReason": "BlockedByClient",
	})
}

func isDocumentType(resourceType string) bool {
	return strings.EqualFold(resourceType, "Document")
}

func wantsResponseStage(resourceType string) bool {
	return isDocumentType(resourceType) || strings.EqualFold(resourceType, "Other")
}

// recordedRefusal is one thing the fence stopped, kept so the act that caused it can report it.
//
// Session is "" when the CDP session could not be traced back to one of ours (an out-of-process
// iframe, or an event on the browser session). Act treats an unattributed refusal as its own:
// imprecise when several sessions act at once, but better than dropping a refusal the agent would
// walk into again.
type recordedRefusal struct {
	Session     browser.SessionID
	Consequence browser.Consequence
	Detail      string
	// Origin is the loopback origin of a ConsequenceLoopback refusal, "" otherwise.
	Origin string
}

// refusalCap bounds the record for the same reason the proxy's does: a page in a loop generates
// refusals faster than anything reads them.
const refusalCap = 256

// recordStatus keeps the HTTP status of the PAGE.
//
// # Why the frame id and not the session
//
// Other recorders resolve cdpToSession[event.Session], but Fetch.enable is on the BROWSER session
// (spec §5.8), so every paused request arrives under that one id and it names no page. The frame id
// does: it is minted per frame browser-wide, and a session's main frame is fixed at creation, so it
// keeps its meaning across every navigation.
//
// # Why no match is the right answer for a frame
//
// The status is the PAGE's. An ad or tracker that 404s in an iframe must not be reported as the
// page's status. A subframe's id matches no session's main frame, so it falls out of the loop
// unrecorded by construction.
func (d *Driver) recordStatus(frame string, status int) {
	if frame == "" {
		return
	}
	d.mu.Lock()
	defer d.mu.Unlock()
	for _, entry := range d.sessions {
		if entry.frameID != frame {
			continue
		}
		// Overwritten rather than accumulated, and deliberately NOT cleared when the document
		// changes: a redirect is two document responses on one frame and the last one is what
		// arrived, and the response reaches here BEFORE the navigation finishes — so clearing on
		// navigation would throw away the status of the page being navigated to.
		entry.status = status
		return
	}
}

func (d *Driver) recordRefusal(session cdp.SessionID, verdict fence.Verdict) {
	d.mu.Lock()
	owner := d.cdpToSession[session]
	d.mu.Unlock()
	d.recordOriginRefusal(owner, verdict.Consequence, verdict.Detail, verdict.Origin)
}

// recordSessionRefusal is the one place a refusal is written down, so refusalTotal and the ring can
// never disagree about how many there have been. The total is separate from len(refusals) precisely
// because the ring forgets: an act that started before an old refusal aged out must not be told that
// the count went backwards.
func (d *Driver) recordSessionRefusal(id browser.SessionID, consequence browser.Consequence, detail string) {
	d.recordOriginRefusal(id, consequence, detail, "")
}

// recordOriginRefusal is recordSessionRefusal for a refusal that names a loopback origin.
func (d *Driver) recordOriginRefusal(id browser.SessionID, consequence browser.Consequence, detail, origin string) {
	d.mu.Lock()
	defer d.mu.Unlock()
	d.refusals = append(d.refusals, recordedRefusal{Session: id, Consequence: consequence, Detail: detail, Origin: origin})
	d.refusalTotal++
	if len(d.refusals) > refusalCap {
		d.refusals = d.refusals[len(d.refusals)-refusalCap:]
	}
}

func (d *Driver) refusalCount() int {
	d.mu.Lock()
	defer d.mu.Unlock()
	return d.refusalTotal
}

// refusalSettle is how long an act waits to see whether the fence stopped what it started.
//
// A click that triggers a request is not synchronous with it, so there is no event to wait on, only
// a window. MEASURED against real Chrome: a form submission from a click takes well over 300ms.
// No fixed window is the whole answer: a refusal arriving after it is carried over and reported on
// the session's NEXT act (see session.reportedUpTo).
const refusalSettle = 1500 * time.Millisecond

// refusalFor waits briefly for a refusal newer than `since` belonging to this session.
func (d *Driver) refusalFor(ctx context.Context, id browser.SessionID, since int) *recordedRefusal {
	found, _ := d.refusalForAt(ctx, id, since)
	return found
}

// refusalForAt is refusalFor with the absolute index of what it found, so a caller can record how
// far it has consumed and not report the same refusal twice.
func (d *Driver) refusalForAt(ctx context.Context, id browser.SessionID, since int) (*recordedRefusal, int) {
	deadline := time.NewTimer(refusalSettle)
	defer deadline.Stop()
	tick := time.NewTicker(15 * time.Millisecond)
	defer tick.Stop()

	for {
		if found, at := d.newRefusal(id, since); found != nil {
			return found, at
		}
		select {
		case <-deadline.C:
			return d.newRefusal(id, since)
		case <-ctx.Done():
			return nil, since
		case <-tick.C:
		}
	}
}

func (d *Driver) newRefusal(id browser.SessionID, since int) (*recordedRefusal, int) {
	d.mu.Lock()
	defer d.mu.Unlock()
	if d.refusalTotal <= since {
		return nil, since
	}
	// The slice is a bounded ring, so translate the absolute count into an index into what is left.
	skip := since - (d.refusalTotal - len(d.refusals))
	if skip < 0 {
		skip = 0
	}
	first := d.refusalTotal - len(d.refusals)
	for offset, refusal := range d.refusals[skip:] {
		if refusal.Session == id || refusal.Session == "" {
			found := refusal
			return &found, first + skip + offset + 1
		}
	}
	return nil, d.refusalTotal
}
