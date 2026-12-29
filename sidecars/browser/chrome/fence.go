// §spec pilar-de-browser

package chrome

import (
	"context"
	"encoding/json"
	"net/url"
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
		d.recordFetch(paused, verdict)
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
		d.recordFetch(paused, verdict)
		d.failRequest(ctx, session, paused.RequestID)
		return
	}

	// Before the CSP branch and on a condition of its own, because the two ask different questions:
	// the header goes on a document that has not got one yet, and the status is worth keeping from
	// EVERY document response — including one already carrying the fence, which is the same page
	// coming through a second time.
	if isDocumentType(paused.ResourceType) && paused.ResponseStatusCode != nil {
		d.recordStatus(paused.FrameID, *paused.ResponseStatusCode)
		d.startBlockCount(paused.FrameID, *paused.ResponseStatusCode)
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
// stuck renderer, not "blocked", and a "page did not load" test would pass for the wrong reason.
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

// blockRecord is one thing that was stopped, kept so an act can report it.
type blockRecord struct {
	Seq int
	// Session is "" when the block cannot be traced to one of ours.
	Session     browser.SessionID
	Consequence browser.Consequence
	Method      string
	URL         string
	// Frame is the frame of a blocked Document request, "" for every other block.
	Frame string
	// Counts is whether the block can refuse an act. Background traffic never does.
	Counts bool
	// Ferry marks a request the ferry refused, listed after everything else.
	Ferry bool
	// Detail is what the fence said. It is never shown: blockDetail picks the fixed sentence.
	Detail string
	// Origin is the loopback origin of a ConsequenceLoopback refusal, "" otherwise.
	Origin string
}

// refusalCap bounds the record for the same reason the proxy's does: a page in a loop generates
// refusals faster than anything reads them.
const refusalCap = 256

// startBlockCount empties the snapshot's count when a new document arrives on a session's main
// frame. It is done here, not once the navigation has been waited for, so that what the new document
// has stopped while loading is still counted. A redirect or a 204 brings no document.
func (d *Driver) startBlockCount(frame string, status int) {
	if status == 204 || status == 205 || status >= 300 && status < 400 {
		return
	}
	d.mu.Lock()
	defer d.mu.Unlock()
	for _, entry := range d.sessions {
		if frame != "" && entry.frameID == frame {
			entry.blocked, entry.blockedLast = 0, browser.Refusal{}
			entry.countStarted = true
		}
	}
}

// recordStatus keeps the HTTP status of the PAGE.
//
// # Why the frame id and not the session
//
// Other recorders resolve cdpToSession[event.Session], but Fetch.enable is on the BROWSER session
// so every paused request arrives under that one id and it names no page. The frame id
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

// sessionOfFrame names the session a frame belongs to, and whether it is that session's main frame.
// Fetch is enabled on the browser session, so the frame id is all a paused request is known by. A
// frame that is neither a main frame nor a registered target (a same-process child frame) has no
// session.
func (d *Driver) sessionOfFrame(frame string) (browser.SessionID, bool) {
	if frame == "" {
		return "", false
	}
	d.mu.Lock()
	defer d.mu.Unlock()
	for id, entry := range d.sessions {
		if entry.frameID == frame {
			return id, true
		}
	}
	return d.targets[frame], false
}

// recordFetch records a paused request the fence refused. It counts against an act when it is the
// page's own navigation, a non-GET document in any frame, or a download. A GET document in a frame
// and anything that is not a document are background traffic.
func (d *Driver) recordFetch(paused fetchPaused, verdict fence.Verdict) {
	owner, main := d.sessionOfFrame(paused.FrameID)
	counts := verdict.Consequence == browser.ConsequenceDownload ||
		isDocumentType(paused.ResourceType) && (main || !strings.EqualFold(paused.Request.Method, "GET"))
	frame := ""
	if isDocumentType(paused.ResourceType) {
		frame = paused.FrameID
	}
	d.record(blockRecord{
		Frame:       frame,
		Session:     owner,
		Consequence: verdict.Consequence,
		Method:      paused.Request.Method,
		URL:         paused.Request.URL,
		Origin:      verdict.Origin,
		Detail:      verdict.Detail,
		Counts:      counts,
	})
}

// recordSessionRefusal records a block that counts and has no request behind it: a new window, a
// form the policy stopped.
func (d *Driver) recordSessionRefusal(id browser.SessionID, consequence browser.Consequence, detail string) {
	d.record(blockRecord{Session: id, Consequence: consequence, Detail: detail, Counts: true})
}

// record is the one place a block is written down. It also counts it on the snapshot of the
// session's document, or of every session's when nobody can be named.
func (d *Driver) record(block blockRecord) {
	block.Method = shownMethod(block.Method)
	block.URL = shownURL(block.URL)
	if block.Session == "" {
		// Nothing about a page nobody can name may reach another session.
		block.URL, block.Origin = "", ""
	}

	d.mu.Lock()
	defer d.mu.Unlock()
	d.blockSeq++
	block.Seq = d.blockSeq
	// Two rings, so background noise cannot evict a counting block before an act reads it.
	ring := &d.noise
	if block.Counts {
		ring = &d.counted
	}
	*ring = append(*ring, block)
	if len(*ring) > refusalCap {
		*ring = (*ring)[len(*ring)-refusalCap:]
	}

	for id, entry := range d.sessions {
		if block.Session != "" && block.Session != id {
			continue
		}
		entry.blocked++
		entry.blockedLast = browser.Refusal{
			Consequence: block.Consequence,
			Detail:      blockDetail(block.Consequence, block.Detail),
		}
	}
}

// shownMethod keeps a method a page made up out of the result.
func shownMethod(method string) string {
	switch upper := strings.ToUpper(method); upper {
	case "", "GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS":
		return upper
	}
	return "OTHER"
}

// stoppedURLLimit bounds a URL the page chose.
const stoppedURLLimit = 300

// shownURL is scheme://host[:port]/path, or nothing: no userinfo, query or fragment, and nothing at
// all for a scheme other than http(s) and ws(s).
func shownURL(raw string) string {
	parsed, err := url.Parse(raw)
	if err != nil || parsed.Host == "" {
		return ""
	}
	switch parsed.Scheme {
	case "http", "https", "ws", "wss":
	default:
		return ""
	}
	shown := parsed.Scheme + "://" + parsed.Host + parsed.EscapedPath()
	if len(shown) > stoppedURLLimit {
		shown = strings.ToValidUTF8(shown[:stoppedURLLimit], "")
	}
	return shown
}

// refusalCount is the sequence number of the latest block.
func (d *Driver) refusalCount() int {
	d.mu.Lock()
	defer d.mu.Unlock()
	return d.blockSeq
}

// refusalSettle is how long an act waits to see whether the fence stopped what it started.
//
// A click that triggers a request is not synchronous with it, so there is no event to wait on, only
// a window. MEASURED against real Chrome: a form submission from a click takes well over 300ms.
// No fixed window is the whole answer: a block arriving after it is carried over and reported on
// the session's NEXT act as `previous-act` (see session.reportedUpTo).
const refusalSettle = 1500 * time.Millisecond

// refusalFor waits briefly for a counting block newer than `since` that concerns this session. Only
// a counting block ends the wait early.
func (d *Driver) refusalFor(ctx context.Context, id browser.SessionID, since int) *blockRecord {
	deadline := time.NewTimer(refusalSettle)
	defer deadline.Stop()
	tick := time.NewTicker(15 * time.Millisecond)
	defer tick.Stop()

	for {
		if found, _ := d.newRefusal(id, since); found != nil {
			return found
		}
		select {
		case <-deadline.C:
		case <-ctx.Done():
		case <-tick.C:
			continue
		}
		// A block already observed prevails over the deadline that cut the wait short.
		found, _ := d.newRefusal(id, since)
		return found
	}
}

// openRefusal is what explains a failed open: a Document block of the opened frame during it, or
// the fence refusing the requested url itself (ws:// and file:// need not leave a block). Blocks of
// other frames, popups and submissions do not explain it.
func (d *Driver) openRefusal(ctx context.Context, id browser.SessionID, frame, url string, since int) *blockRecord {
	find := func() *blockRecord {
		d.mu.Lock()
		defer d.mu.Unlock()
		for _, block := range d.counted {
			if block.Seq > since && block.Frame == frame && (block.Session == id || block.Session == "") {
				return &block
			}
		}
		return nil
	}
	deadline := time.NewTimer(refusalSettle)
	defer deadline.Stop()
	tick := time.NewTicker(15 * time.Millisecond)
	defer tick.Stop()
	for waiting := true; waiting; {
		if found := find(); found != nil {
			return found
		}
		select {
		case <-deadline.C:
			waiting = false
		case <-ctx.Done():
			waiting = false
		case <-tick.C:
		}
	}
	if found := find(); found != nil {
		return found
	}
	verdict := fence.Decide(d.policy, fence.Request{Method: "GET", URL: url, ResourceType: "Document"})
	if verdict.Allow {
		return nil
	}
	return &blockRecord{Consequence: verdict.Consequence, Detail: verdict.Detail, Origin: verdict.Origin}
}

// newRefusal is the first counting block after `since` of this session, or of no session, with its
// sequence number. Another session's block is never returned.
func (d *Driver) newRefusal(id browser.SessionID, since int) (*blockRecord, int) {
	d.mu.Lock()
	defer d.mu.Unlock()
	for _, block := range d.counted {
		if block.Seq > since && (block.Session == id || block.Session == "") {
			return &block, block.Seq
		}
	}
	return nil, d.blockSeq
}

// stoppedLimit is how many blocks one result lists.
const stoppedLimit = 5

// collectBlocks reads everything recorded since the session was last told and moves its mark.
//
// started is the sequence when the act began and gesture when its first gesture was sent. The first
// counting block after the gesture is returned apart, to refuse the act, when refuse is set. A
// counting block from before the act is listed as `previous-act`; background blocks from before it
// are dropped, as is a session-less block the gesture cannot have caused.
func (d *Driver) collectBlocks(entry *session, started, gesture int, refuse bool) (*blockRecord, []browser.Stopped) {
	d.mu.Lock()
	defer d.mu.Unlock()
	mark := entry.reportedUpTo
	entry.reportedUpTo = d.blockSeq

	var first *blockRecord
	var counting, others, ferried []browser.Stopped
	add := func(list *[]browser.Stopped, block blockRecord) {
		attribution := "during"
		if block.Seq <= started {
			attribution = "previous-act"
		}
		*list = append(*list, browser.Stopped{
			Consequence: block.Consequence,
			Method:      block.Method,
			URL:         block.URL,
			Attribution: attribution,
		})
	}
	for _, block := range d.counted {
		mine := block.Session == entry.id
		if block.Seq <= mark || !mine && (block.Session != "" || block.Seq <= gesture) {
			continue
		}
		if refuse && first == nil && block.Seq > gesture {
			first = &block
			continue
		}
		add(&counting, block)
	}
	for _, block := range d.noise {
		if block.Seq <= mark || block.Seq <= started || block.Session != entry.id {
			continue
		}
		if block.Ferry {
			add(&ferried, block)
		} else {
			add(&others, block)
		}
	}

	stopped := append(append(counting, others...), ferried...)
	if len(stopped) > stoppedLimit {
		stopped = stopped[:stoppedLimit]
	}
	return first, stopped
}
