// §spec pilar-de-browser

package chrome

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"mime"
	"net"
	"net/http"
	"net/url"
	"strconv"
	"strings"
	"time"
	"unicode/utf8"

	"nucleosbrowser/browser"
	"nucleosbrowser/cdp"
	"nucleosbrowser/fence"

	"golang.org/x/net/publicsuffix"
)

// The ferry: how a page gets its own content without the fence opening a channel for it.
//
// # The problem the CSP cannot express
//
// `connect-src 'none'` closes fetch, XHR, EventSource and beacons and cannot be narrowed to an
// allowlist: CSP3 scheme matching makes `https:` match `wss:` too, and `wss:` is invisible to the
// CDP interception and to the proxy (a plain CONNECT). So the choice was "no modern web" or an open
// bidirectional channel to hosts the person is logged into, which the fence promises never to give.
//
// # The way out
//
// The channel stays closed; the page can ASK US to make one request. A script injected before every
// document replaces `fetch` with one that hands the url to a CDP binding; the driver checks it
// against rules of its own and, if it passes, has the BROWSER load it (same profile, same cookie
// jar, through the fence's own interception).
//
// # Why this is not a hole
//
// A hostile page can delete or replace the shim or call the binding directly; none of that
// escalates, because the shim is a SERVICE, not the boundary. The boundary is [Driver.serveFerry]'s
// rules, and anything outside the ferry still meets `connect-src 'none'`. The origin comes from the
// execution context Chromium reports, never from the page.
//
// # What it deliberately does not do
//
//   - Cross-origin beyond what an unfenced browser allows. The rule is the BROWSER'S, applied by us:
//     the target must be a site this profile admits, and the response must carry the
//     `Access-Control-Allow-*` headers a real browser demands, with credentials only where the
//     request asked and the server agreed. A server that does not opt in is not read.
//   - Anything but GET and HEAD. A write is the consequence the fence exists to refuse.
//   - Sockets: a socket is a channel, and a channel is the thing being refused.
//   - Streams. `EventSource` is not shimmed (it meets the CSP and `csp.go` reports it) and a `fetch`
//     of `text/event-stream` is refused once the headers say so; the ferry carries answers that end.
//   - XMLHttpRequest beyond the plain asynchronous text case. What the shim cannot do properly it
//     leaves to the real XHR, which the CSP refuses and `csp.go` reports.

const (
	// ferryBinding is what the page calls. Prefixed and unlikely: it lands in the page's own global
	// namespace.
	ferryBinding = "__nucleosFerry"
	// ferryReply is how the answer gets back in.
	ferryReply = "__nucleosFerryReply"
	// changeBinding is the page saying it just redrew itself. Acts that change a page without asking
	// us for anything (a menu opening, a route rendering from memory) would otherwise leave the wait
	// after an act nothing to watch.
	changeBinding = "__nucleosChanged"
	// changeBudget stops a page that never settles from talking to us forever; reached, the observer
	// disconnects (about a minute of continuous change at one report per changeDebounce).
	changeBudget = 1500
	// ferryBudget bounds how many requests one document may ask us to make; past it a request is
	// refused and the refusal is counted where the agent will see it.
	ferryBudget = 200
	// ferryBodyCap bounds one response. The body crosses back through a Runtime.evaluate.
	ferryBodyCap = 4 << 20
	// ferryTimeout bounds one carried request.
	ferryTimeout = 30 * time.Second
	// ferryBodyWithin bounds the BODY, once the headers have arrived. Separate from ferryTimeout: a
	// server that answers and never stops is a stream, and the ferry carries documents; held to the
	// outer bound a stream fails thirty seconds late, which reads like the network, not a rule.
	ferryBodyWithin = 10 * time.Second
)

// ferryShim is injected before every document.
//
// It replaces `fetch` wholesale and `XMLHttpRequest` only where it can be honest — see the package
// comment. `Response` is built from the real constructor, so a page that inspects what it got sees
// the type it expects rather than a shape we invented.
// The two numbers the observer needs, rendered once so the JavaScript cannot drift from the Go
// constants.
var (
	changeBudgetJS   = strconv.Itoa(changeBudget)
	changeDebounceJS = strconv.Itoa(int(changeDebounce / time.Millisecond))
)

var ferryShim = `(() => {
  if (globalThis.` + ferryReply + `) { return; }

  // The page telling us it changed. Debounced hard and budgeted, because a MutationObserver on a
  // whole document fires per node on a render and this crosses a socket: undebounced, a page that
  // draws a list would send thousands of these to say one thing.
  // Named queued rather than waiting, because the ferry below already uses that word for the
  // promise it is holding, and two things called the same in one script is how a later edit joins
  // two scopes by accident. No backtick in here either: this whole script is a Go raw string.
  let reported = 0, queued = false;
  const changed = () => {
    if (queued || reported >= ` + changeBudgetJS + `) { return; }
    queued = true;
    setTimeout(() => {
      queued = false;
      reported++;
      try { ` + changeBinding + `(''); } catch (e) {}
      if (reported >= ` + changeBudgetJS + `) { watcher.disconnect(); }
    }, ` + changeDebounceJS + `);
  };
  // On the document object and not on documentElement: this runs before the document has one.
  const watcher = new MutationObserver(changed);
  try {
    watcher.observe(document, {childList: true, subtree: true, characterData: true});
  } catch (e) {}

  const pending = new Map();
  let next = 0;
  globalThis.` + ferryReply + ` = (answer) => {
    const waiting = pending.get(answer.id);
    if (!waiting) { return; }
    pending.delete(answer.id);
    waiting(answer);
  };
  const ask = (url, method, credentials) => new Promise((resolve) => {
    const id = ++next;
    pending.set(id, resolve);
    try {
      ` + ferryBinding + `(JSON.stringify({id: id, url: String(url), method: String(method || 'GET'), credentials: String(credentials || 'same-origin')}));
    } catch (e) {
      pending.delete(id);
      resolve({id: id, ok: false, detail: String(e)});
    }
  });

  globalThis.fetch = function (input, init) {
    // 'same-origin' is fetch's own default, and it is what decides whether the profile's cookies
    // are spent. Read from the call rather than assumed, so a cross-origin request the page made
    // without credentials is carried without them.
    let url = input, method = 'GET', credentials = 'same-origin';
    if (input && typeof input === 'object' && 'url' in input) {
      url = input.url; method = input.method || 'GET';
      if (input.credentials) { credentials = input.credentials; }
    }
    if (init && init.method) { method = init.method; }
    if (init && init.credentials) { credentials = init.credentials; }
    return ask(url, method, credentials).then((answer) => {
      if (!answer.ok) { throw new TypeError('Failed to fetch: ' + (answer.detail || 'refused')); }
      return new Response(answer.body, {status: answer.status, headers: answer.headers || {}});
    });
  };

  const Real = globalThis.XMLHttpRequest;
  function Ferried() {
    this._method = 'GET'; this._url = ''; this._async = true; this._fallback = null;
    this.readyState = 0; this.status = 0; this.statusText = ''; this.responseText = '';
    this.response = ''; this.responseURL = ''; this.responseType = '';
    this.onreadystatechange = null; this.onload = null; this.onerror = null; this.onloadend = null;
    this._listeners = {}; this._headers = ''; this.withCredentials = false;
  }
  Ferried.prototype.open = function (method, url, isAsync) {
    this._method = String(method || 'GET').toUpperCase();
    this._url = url; this._async = isAsync !== false;
    this.readyState = 1; this._fire('readystatechange');
  };
  Ferried.prototype.setRequestHeader = function () {};
  Ferried.prototype.getAllResponseHeaders = function () { return this._headers; };
  Ferried.prototype.getResponseHeader = function () { return null; };
  Ferried.prototype.abort = function () {};
  Ferried.prototype.addEventListener = function (name, fn) {
    (this._listeners[name] = this._listeners[name] || []).push(fn);
  };
  Ferried.prototype.removeEventListener = function (name, fn) {
    const all = this._listeners[name] || [];
    const at = all.indexOf(fn);
    if (at >= 0) { all.splice(at, 1); }
  };
  Ferried.prototype._fire = function (name) {
    const direct = this['on' + name];
    if (typeof direct === 'function') { try { direct.call(this, {type: name}); } catch (e) {} }
    for (const fn of (this._listeners[name] || [])) { try { fn.call(this, {type: name}); } catch (e) {} }
  };
  Ferried.prototype.send = function () {
    // Everything the shim cannot do properly, the real one still does — and the fence refuses it,
    // loudly, which is better than this pretending.
    const plain = this.responseType === '' || this.responseType === 'text' || this.responseType === 'json';
    if (!this._async || !plain) {
      const real = new Real();
      real.open(this._method, this._url, this._async);
      real.send();
      return;
    }
    ask(this._url, this._method, this.withCredentials ? 'include' : 'same-origin').then((answer) => {
      if (!answer.ok) { this.readyState = 4; this._fire('readystatechange'); this._fire('error'); this._fire('loadend'); return; }
      this.status = answer.status; this.statusText = '';
      this.responseText = answer.body || '';
      this.responseURL = answer.url || this._url;
      this._headers = answer.headerText || '';
      this.response = this.responseType === 'json' ? (() => { try { return JSON.parse(this.responseText); } catch (e) { return null; } })() : this.responseText;
      this.readyState = 4;
      this._fire('readystatechange'); this._fire('load'); this._fire('loadend');
    });
  };
  Ferried.DONE = 4; Ferried.LOADING = 3; Ferried.HEADERS_RECEIVED = 2; Ferried.OPENED = 1; Ferried.UNSENT = 0;
  Ferried.prototype.DONE = 4;
  globalThis.XMLHttpRequest = Ferried;
})();`

// executionContext is what a page's world is, as far as the ferry needs to know it.
//
// Origin comes from Chromium and not from the page, which is the whole reason it is kept here: the
// same-origin rule is worth nothing if the thing being restricted gets to say where it is.
type executionContext struct {
	origin string
	frame  string
	// name is the world's name as Chromium reports it: empty for a page's own, panelWorld for the
	// panel's. It is what tells the two apart, and it comes from the browser, never the page.
	name string
}

// armFerry installs the binding and the shim on a target.
//
// Best effort throughout, and deliberately: a session that could not be armed loses a convenience,
// not a protection. The channel is shut by the CSP either way.
func (d *Driver) armFerry(ctx context.Context, on cdp.SessionID) {
	if _, err := d.conn.Call(ctx, on, "Runtime.enable", nil); err != nil {
		return
	}
	if _, err := d.conn.Call(ctx, on, "Runtime.addBinding", map[string]any{"name": ferryBinding}); err != nil {
		return
	}
	// Best effort, and separately: without it the page loses the wait after an act that redraws
	// without fetching, which is a worse reading rather than a weaker fence.
	_, _ = d.conn.Call(ctx, on, "Runtime.addBinding", map[string]any{"name": changeBinding})
	_, _ = d.conn.Call(ctx, on, "Page.addScriptToEvaluateOnNewDocument", map[string]any{
		"source": ferryShim,
	})
}

// onRuntimeEvent tracks where a page's worlds are, and hears it ask for something.
func (d *Driver) onRuntimeEvent(event cdp.Event) {
	switch event.Method {
	case "Runtime.executionContextCreated":
		var params struct {
			Context struct {
				ID      int64  `json:"id"`
				Origin  string `json:"origin"`
				Name    string `json:"name"`
				AuxData struct {
					FrameID string `json:"frameId"`
				} `json:"auxData"`
			} `json:"context"`
		}
		if err := json.Unmarshal(event.Params, &params); err != nil {
			return
		}
		d.mu.Lock()
		d.contexts[contextKey{session: event.Session, id: params.Context.ID}] = executionContext{
			origin: params.Context.Origin,
			frame:  params.Context.AuxData.FrameID,
			name:   params.Context.Name,
		}
		d.mu.Unlock()
		if params.Context.Name == panelWorld {
			go d.replayPanel(event.Session, params.Context.ID)
		}

	case "Runtime.executionContextsCleared":
		d.mu.Lock()
		for key := range d.contexts {
			if key.session == event.Session {
				delete(d.contexts, key)
			}
		}
		d.mu.Unlock()

	case "Runtime.bindingCalled":
		var params struct {
			Name      string `json:"name"`
			Payload   string `json:"payload"`
			ContextID int64  `json:"executionContextId"`
		}
		if err := json.Unmarshal(event.Params, &params); err != nil {
			return
		}
		switch params.Name {
		case changeBinding:
			// Inline, because it is a timestamp. Anything heavier here would be paid per redraw.
			d.noteChange(event.Session)
		case ferryBinding:
			// On a goroutine, always: handlers run in order on one dispatch loop, so carrying a
			// request inline would hold up every other event for as long as the network takes.
			go d.serveFerry(event.Session, params.ContextID, params.Payload)
		case panelBinding:
			// Judged inline: it is a lookup and a channel send, and message order matters.
			d.panelCalled(event.Session, params.ContextID, params.Payload)
		}
	}
}

// ferryAsk is what the shim sends.
type ferryAsk struct {
	ID     int64  `json:"id"`
	URL    string `json:"url"`
	Method string `json:"method"`
	// Credentials is fetch's own vocabulary ("omit", "same-origin", "include"). It must come from the
	// call and be decided before the response, because CORS is specified in terms of it.
	Credentials string `json:"credentials"`
}

// ferryAnswer is what goes back.
type ferryAnswer struct {
	ID         int64             `json:"id"`
	OK         bool              `json:"ok"`
	Status     int               `json:"status,omitempty"`
	Body       string            `json:"body,omitempty"`
	URL        string            `json:"url,omitempty"`
	Headers    map[string]string `json:"headers,omitempty"`
	HeaderText string            `json:"headerText,omitempty"`
	Detail     string            `json:"detail,omitempty"`
}

// serveFerry decides on one request, carries it if it passes, and answers either way.
func (d *Driver) serveFerry(on cdp.SessionID, contextID int64, payload string) {
	var ask ferryAsk
	if err := json.Unmarshal([]byte(payload), &ask); err != nil || ask.ID == 0 {
		return
	}

	d.mu.Lock()
	owner, known := d.cdpToSession[on]
	context, placed := d.contexts[contextKey{session: on, id: contextID}]
	entry, live := d.sessions[owner]
	spent := 0
	if live {
		entry.ferried++
		spent = entry.ferried
		// Counted down however this returns, because a wait for the page waits on this and a leak
		// here is a session that never reports itself finished.
		defer d.carryingOne(entry)()
	}
	d.mu.Unlock()

	refuse := func(detail string) {
		if known {
			d.record(blockRecord{
				Session: owner, Consequence: browser.ConsequencePageRequest,
				Method: ask.Method, URL: ask.URL, Ferry: true,
			})
		}
		d.answerFerry(on, contextID, ferryAnswer{ID: ask.ID, OK: false, Detail: detail})
	}

	if !known || !placed {
		refuse("this session cannot carry requests")
		return
	}
	if spent > ferryBudget {
		refuse(fmt.Sprintf("this page has already asked for %d requests", ferryBudget))
		return
	}
	switch strings.ToUpper(ask.Method) {
	case "GET", "HEAD":
	default:
		// The method rule, and it is the same one the fence applies: a write is the consequence
		// the fence exists to refuse, and the ferry is not a way around it.
		refuse(strings.ToUpper(ask.Method) + " has a consequence; the fence carries GET and HEAD")
		return
	}

	target, err := url.Parse(strings.TrimSpace(ask.URL))
	if err != nil {
		refuse("that is not a url")
		return
	}
	if !target.IsAbs() {
		base, baseErr := url.Parse(context.origin)
		if baseErr != nil {
			refuse("nothing to resolve a relative url against")
			return
		}
		target = base.ResolveReference(target)
	}
	// The origin is the one Chromium reports for the calling world, never the one the page claims:
	// a restriction the restricted thing gets to describe is not one.
	origin := target.Scheme + "://" + target.Host
	sameOrigin := strings.EqualFold(origin, context.origin)
	if !sameOrigin {
		// Off the page's own origin, the profile's allowlist answers first: a site this profile
		// would not open is not one it will read from either.
		if verdict := fence.Decide(d.policy, fence.Request{
			Method:       "GET",
			URL:          target.String(),
			ResourceType: "Document",
		}); !verdict.Allow {
			refuse(fmt.Sprintf("this profile does not admit %s", origin))
			return
		}
	}

	// Whether the profile's cookies are spent. Same-origin they are, unless the call said otherwise;
	// cross-origin they are not, unless the call asked — which is fetch's own default, and the half
	// of CORS that decides which answer the server has to give.
	credentialed := sameOrigin
	switch strings.ToLower(strings.TrimSpace(ask.Credentials)) {
	case "omit":
		credentialed = false
	case "include":
		credentialed = true
	}

	ctx, cancel := context2(ferryTimeout)
	defer cancel()

	status, body, headers, err := d.carry(ctx, on, context.origin, target.String(), credentialed, !sameOrigin)
	if err != nil {
		refuse(err.Error())
		return
	}

	lines := make([]string, 0, len(headers))
	for name, value := range headers {
		lines = append(lines, name+": "+value)
	}
	d.answerFerry(on, contextID, ferryAnswer{
		ID:         ask.ID,
		OK:         true,
		Status:     status,
		Body:       body,
		URL:        target.String(),
		Headers:    headers,
		HeaderText: strings.Join(lines, "\r\n"),
	})
}

// carryingOne counts one request in flight and returns what counts it out. Called with d.mu held;
// the returned func takes it itself.
//
// The count-down applies only in the epoch the count-up happened in: a navigation in between has
// already zeroed the count for the new document, and taking one off THAT would report it ready with
// its own requests still out.
func (d *Driver) carryingOne(entry *session) func() {
	entry.carrying++
	epoch := entry.ferryEpoch
	return func() {
		d.mu.Lock()
		defer d.mu.Unlock()
		if entry.ferryEpoch == epoch && entry.carrying > 0 {
			entry.carrying--
		}
	}
}

// context2 is context.WithTimeout, named apart because `context` is a variable in serveFerry.
func context2(within time.Duration) (context.Context, context.CancelFunc) {
	return context.WithTimeout(context.Background(), within)
}

// carry makes the request the page asked for, and reads the body back.
//
// # Why this process and not the browser
//
// MEASURED against the pinned build: `Network.loadNetworkResource` cannot be used. Charged to a
// frame it inherits that frame's CSP and fails with "CSP violation" (our own `connect-src 'none'`);
// charged to no frame it answers "Parameter frameId must be provided for frame targets"; and the
// browser session has no Network domain. (Testing against the CONTROL browser, which has no
// injected CSP, hides all of this.)
//
// So the request is made here, and the profile's cookies are fetched and put back by hand
// ([Driver.cookiesFor], [Driver.keepCookies]).
//
// # What keeps this from being a second way out of the machine
//
// The fence's own rules: `fence.Decide`, the function the CDP interception calls on every request,
// runs here on the same shape of request. [Driver.serveFerry] has already answered the origin
// question, and a response from another origin must pass the CORS check a browser applies before
// letting a page read it.
func (d *Driver) carry(ctx context.Context, on cdp.SessionID, origin, target string, credentialed, crossOrigin bool) (int, string, map[string]string, error) {
	verdict := fence.Decide(d.policy, fence.Request{
		Method:       "GET",
		URL:          target,
		ResourceType: "XHR",
	})
	if !verdict.Allow {
		return 0, "", nil, fmt.Errorf("%s", verdict.Detail)
	}

	// Its own cancel, so the body can be given a shorter deadline than the exchange once the
	// headers are in. Cancelling this is what stops a read that would otherwise never return.
	bodyCtx, stopBody := context.WithCancel(ctx)
	defer stopBody()

	request, err := http.NewRequestWithContext(bodyCtx, http.MethodGet, target, nil)
	if err != nil {
		return 0, "", nil, err
	}
	request.Header.Set("Accept", "*/*")
	request.Header.Set("Referer", origin+"/")
	if crossOrigin {
		// Without Origin a correctly configured API returns no Access-Control-Allow-Origin, and
		// the refusal below would report a rule the server was never asked to apply.
		request.Header.Set("Origin", origin)
	}

	// A redirect that leaves the page's origin makes this a cross-origin read whatever it started
	// as, so the check below applies from that point on. Written by CheckRedirect and read after Do
	// returns, which is safe because CheckRedirect runs on this goroutine, inside the call.
	strayed := false
	client := &http.Client{
		Timeout: ferryTimeout,
		// The fence's own dialer and no environment proxy. The default transport dials by NAME and
		// honours HTTP(S)_PROXY, so a name resolving to this machine reached the núcleo's API from
		// here even where the proxy refused it — see [fence.Dialer].
		Transport: ferryTransport,
		// The profile's cookies, asked for and put back per hop at the url of THAT hop, and with
		// SameSite applied against the page that asked. See [ferryJar].
		Jar: &ferryJar{d: d, ctx: ctx, on: on, initiator: origin, credentialed: credentialed},
		// A redirect is a new request and gets the same rule: the page's own origin, or a site this
		// profile admits.
		CheckRedirect: func(hop *http.Request, via []*http.Request) error {
			if len(via) >= 5 {
				return fmt.Errorf("too many redirects")
			}
			hopOrigin := hop.URL.Scheme + "://" + hop.URL.Host
			if strings.EqualFold(hopOrigin, origin) {
				return nil
			}
			strayed = true
			if verdict := fence.Decide(d.policy, fence.Request{
				Method:       "GET",
				URL:          hop.URL.String(),
				ResourceType: "Document",
			}); !verdict.Allow {
				return fmt.Errorf("it redirected to %s, which this profile does not admit", hopOrigin)
			}
			return nil
		},
	}
	response, err := client.Do(request)
	if err != nil {
		return 0, "", nil, fmt.Errorf("the request did not complete: %w", err)
	}
	defer response.Body.Close()

	if crossOrigin || strayed {
		if err := corsAllows(response.Header, origin, credentialed); err != nil {
			return 0, "", nil, err
		}
	}

	if streaming(response.Header.Get("Content-Type")) {
		// At the headers, where the server declares it; reading on would answer thirty seconds
		// late, which looks like a broken network rather than a rule.
		return 0, "", nil, fmt.Errorf("that is a stream, and the fence carries answers that end")
	}

	// A body that does not end and never said so. Undeclared, so it cannot be refused at the
	// headers the way a stream can; bounded instead, and named for what it was.
	tooSlow := time.AfterFunc(ferryBodyWithin, stopBody)
	defer tooSlow.Stop()

	body, err := io.ReadAll(io.LimitReader(response.Body, ferryBodyCap+1))
	if err != nil {
		if bodyCtx.Err() != nil && ctx.Err() == nil {
			return 0, "", nil, fmt.Errorf("the answer did not finish arriving within %s", ferryBodyWithin)
		}
		return 0, "", nil, err
	}
	if len(body) > ferryBodyCap {
		return 0, "", nil, fmt.Errorf("the answer is larger than the fence carries (%d bytes)", ferryBodyCap)
	}
	if !utf8.Valid(body) {
		// The ferry is for the text a page renders itself from. Saying so is better than handing back
		// replacement characters the page will parse as its data.
		return 0, "", nil, fmt.Errorf("the answer is not text, and the fence carries text")
	}

	headers := make(map[string]string, len(response.Header))
	for name := range response.Header {
		headers[name] = response.Header.Get(name)
	}
	return response.StatusCode, string(body), headers, nil
}

// corsAllows is the browser's own rule for whether a page may READ a cross-origin response.
//
// The rule, in the order the specification states it. A resource open to everyone answers with a
// wildcard and is read without credentials; one open to a single origin names it and may be read
// with credentials if it also says so. A wildcard together with credentials does not exist: it would
// let any page read with the visitor's cookies.
//
// The refusals name what was missing rather than saying "blocked": "this cannot work" differs from
// "the page asked wrong".
func corsAllows(header http.Header, origin string, credentialed bool) error {
	allowed := strings.TrimSpace(header.Get("Access-Control-Allow-Origin"))
	if allowed == "" {
		return fmt.Errorf("%s does not let another origin read this: no Access-Control-Allow-Origin", hostOf(origin))
	}
	if credentialed {
		if !strings.EqualFold(strings.TrimSpace(header.Get("Access-Control-Allow-Credentials")), "true") {
			return fmt.Errorf("%s does not allow a credentialed read: no Access-Control-Allow-Credentials", hostOf(origin))
		}
		if allowed == "*" {
			// A browser refuses this too. A wildcard answers "anyone", and it cannot be the answer
			// to "anyone, holding this person's session".
			return fmt.Errorf("a wildcard Access-Control-Allow-Origin cannot admit a credentialed read")
		}
	}
	if allowed != "*" && !strings.EqualFold(allowed, origin) {
		return fmt.Errorf("this is readable by %s and the page is %s", allowed, origin)
	}
	return nil
}

// streaming reports whether the server said this answer is a stream rather than a document.
//
// By the parsed media type only: `text/event-stream; charset=utf-8` is the same declaration as the
// bare type, which a substring check could miss.
func streaming(contentType string) bool {
	kind, _, err := mime.ParseMediaType(strings.TrimSpace(contentType))
	if err != nil {
		return false
	}
	return strings.EqualFold(kind, "text/event-stream")
}

// hostOf is an origin without its scheme, for a refusal a person reads.
func hostOf(origin string) string {
	if parsed, err := url.Parse(origin); err == nil && parsed.Host != "" {
		return parsed.Host
	}
	return origin
}

// ferryDialer and ferryTransport carry every ferried request. One transport for the process, so
// connections are pooled the way a browser pools them; the dialer is a variable so a test can give it
// a resolver that answers the way an attacker's DNS would.
var (
	ferryDialer    = &fence.Dialer{Timeout: 10 * time.Second}
	ferryTransport = fence.NewTransport(ferryDialer)
)

// ferryJar is the profile's cookie jar as [http.Client] sees it, one per carried request.
//
// A jar rather than one Cookie header, because a redirect is a new request: the client calls Cookies
// and SetCookies per hop with that hop's url.
//
// Nothing is kept here. Every call goes to the browser, because the profile is the identity
// and a second store would drift from it.
type ferryJar struct {
	d            *Driver
	ctx          context.Context
	on           cdp.SessionID
	initiator    string
	credentialed bool
}

// Cookies is what the browser would have sent to u from this page. None when the call did not ask
// for credentials, and on a cross-site request only SameSite=None ones (Lax, Strict, and unspecified
// which Chromium treats as Lax must not ride on a request another site started).
func (j *ferryJar) Cookies(u *url.URL) []*http.Cookie {
	if !j.credentialed {
		return nil
	}
	crossSite := !sameSite(j.initiator, u)
	held := j.d.cookiesFor(j.ctx, j.on, u.String())
	out := make([]*http.Cookie, 0, len(held))
	for _, cookie := range held {
		if crossSite && !strings.EqualFold(cookie.SameSite, "None") {
			continue
		}
		out = append(out, &http.Cookie{Name: cookie.Name, Value: cookie.Value})
	}
	return out
}

// SetCookies puts what u answered back into the profile, under u. A request that did not carry
// credentials does not keep them either — fetch ignores Set-Cookie when credentials are omitted —
// and a cross-site answer may only set a SameSite=None cookie, which is the rule Chromium applies
// to a cross-site subresource response.
func (j *ferryJar) SetCookies(u *url.URL, cookies []*http.Cookie) {
	if !j.credentialed || len(cookies) == 0 {
		return
	}
	if !sameSite(j.initiator, u) {
		kept := make([]*http.Cookie, 0, len(cookies))
		for _, cookie := range cookies {
			if cookie.SameSite == http.SameSiteNoneMode {
				kept = append(kept, cookie)
			}
		}
		cookies = kept
	}
	j.d.keepCookies(j.ctx, j.on, u.String(), cookies)
}

// sameSite is the schemeful same-site test: the same scheme and the same registrable domain. An
// origin with no host — an opaque one, "null" — is the same site as nothing.
func sameSite(initiator string, target *url.URL) bool {
	from, err := url.Parse(initiator)
	if err != nil || from.Hostname() == "" || target.Hostname() == "" {
		return false
	}
	return strings.EqualFold(from.Scheme, target.Scheme) && siteOf(from.Hostname()) == siteOf(target.Hostname())
}

// siteOf is a host's registrable domain, or the host itself when it has none — an address, a
// single-label name, or a public suffix on its own.
func siteOf(host string) string {
	host = strings.ToLower(strings.TrimSuffix(host, "."))
	if net.ParseIP(host) != nil {
		// An address is its own site. The suffix list knows nothing of addresses and would call
		// 10.0.0.1 and 192.168.0.1 the same site, "0.1".
		return host
	}
	if site, err := publicsuffix.EffectiveTLDPlusOne(host); err == nil {
		return site
	}
	return host
}

// heldCookie is one cookie as Network.getCookies reports it, as much of it as the jar needs.
type heldCookie struct {
	Name     string `json:"name"`
	Value    string `json:"value"`
	SameSite string `json:"sameSite"`
}

// cookiesFor asks the BROWSER what it would have sent, which is the only place that knows.
//
// Through CDP rather than a jar of our own (the profile is the identity). httpOnly
// cookies come back here too, which authenticated API calls need.
func (d *Driver) cookiesFor(ctx context.Context, on cdp.SessionID, target string) []heldCookie {
	result, err := d.conn.Call(ctx, on, "Network.getCookies", map[string]any{"urls": []string{target}})
	if err != nil {
		return nil
	}
	var payload struct {
		Cookies []heldCookie `json:"cookies"`
	}
	if err := json.Unmarshal(result, &payload); err != nil {
		return nil
	}
	return payload.Cookies
}

// keepCookies puts what the server set back into the profile.
//
// Without it a session-refreshing endpoint works once, then the profile disagrees with the site
// about its session, with no symptom until a login expires early.
func (d *Driver) keepCookies(ctx context.Context, on cdp.SessionID, target string, cookies []*http.Cookie) {
	if len(cookies) == 0 {
		return
	}
	entries := make([]map[string]any, 0, len(cookies))
	for _, cookie := range cookies {
		entry := map[string]any{
			"name":     cookie.Name,
			"value":    cookie.Value,
			"url":      target,
			"httpOnly": cookie.HttpOnly,
			"secure":   cookie.Secure,
		}
		// SameSite must survive: Chromium treats an unspecified one as Lax, so a dropped
		// SameSite=None silently narrows the cookie.
		if same := sameSiteName(cookie.SameSite); same != "" {
			entry["sameSite"] = same
		}
		if cookie.Path != "" {
			entry["path"] = cookie.Path
		}
		if cookie.Domain != "" {
			entry["domain"] = cookie.Domain
		}
		if !cookie.Expires.IsZero() {
			entry["expires"] = float64(cookie.Expires.Unix())
		}
		entries = append(entries, entry)
	}
	_, _ = d.conn.Call(ctx, on, "Network.setCookies", map[string]any{"cookies": entries})
}

// sameSiteName is Go's parse of the attribute in the word CDP expects, or "" when the server did
// not state one, which is not the same as stating a default and is left to Chromium.
func sameSiteName(mode http.SameSite) string {
	switch mode {
	case http.SameSiteLaxMode:
		return "Lax"
	case http.SameSiteStrictMode:
		return "Strict"
	case http.SameSiteNoneMode:
		return "None"
	default:
		return ""
	}
}

// answerFerry resolves the promise the shim is holding.
func (d *Driver) answerFerry(on cdp.SessionID, contextID int64, answer ferryAnswer) {
	encoded, err := json.Marshal(answer)
	if err != nil {
		return
	}
	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	// If the page removed the function there is nothing to resolve and nothing to do about it. It
	// removed its own way of hearing the answer.
	_, _ = d.conn.Call(ctx, on, "Runtime.evaluate", map[string]any{
		"expression":    fmt.Sprintf("globalThis.%s && globalThis.%s(%s)", ferryReply, ferryReply, encoded),
		"contextId":     contextID,
		"returnByValue": true,
	})
}
