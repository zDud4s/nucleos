// §spec pilar-de-browser

package fence

import "strings"

// HeaderName is the header the fence adds to every document response it lets through.
const HeaderName = "Content-Security-Policy"

// Directives is the fence's policy, and it is the layer that closes what CDP cannot see.
//
//   - connect-src 'none' closes fetch, XHR, EventSource, sendBeacon and WebSocket in both schemes.
//     CSP matches a wss: url against connect-src, and no source expression can admit https: while
//     refusing wss:, so there is no middle setting. A blob: document inherits it from its parent,
//     which is the only thing that contains a blob: navigation at all.
//
//   - form-action http: https: is deliberately loose. 'none' decided by what an element IS rather
//     than by what leaves the machine: <a href> was allowed and a GET <form> refused, though both
//     are the same GET, and it broke every search box and pager. It also raced the method filter on
//     a POST form: when CSP won, the renderer abandoned the submission before a request existed, so
//     Fetch never paused and the agent heard the weaker refusal. Now a form may only submit somewhere
//     the fence can SEE it; the allowlist and the method filter decide the rest. Chrome already
//     refuses javascript: and data: actions, so this closes blob: and nothing else.
//
//   - object-src 'none' and base-uri 'none' are the two directives whose absence quietly re-opens the
//     others: a plugin document is not governed by connect-src, and a rewritten <base> changes what
//     every relative url in the page resolves to.
//
//   - webrtc 'block' is CSP3, and Chrome 151 ignores it (createOffer still returns an SDP). It is
//     sent anyway: an unknown directive does not invalidate the rest of the policy, and the hole
//     closes the day Chrome implements it.
//
// Deliberately NOT here: script-src, img-src, style-src. The fence bounds what leaves the machine,
// not what the page renders; a page that cannot run its scripts is one the agent cannot read.
const Directives = "connect-src 'none'; form-action http: https:; object-src 'none'; base-uri 'none'; webrtc 'block'"

// Header is one response header, in the shape CDP's Fetch.continueResponse wants.
type Header struct {
	Name  string `json:"name"`
	Value string `json:"value"`
}

// InjectCSP appends the fence's policy to a response's headers.
//
// APPENDS. Never replaces, and never merges into a policy the page already sent. Two CSP headers
// intersect — the browser enforces both, and the stricter wins every directive — so a page cannot
// loosen ours by sending its own, and we cannot accidentally loosen the page's by rewriting it. A
// version of this that parsed the existing header and merged the directives would be able to get
// that wrong; this one cannot.
func InjectCSP(headers []Header) []Header {
	out := make([]Header, 0, len(headers)+1)
	out = append(out, headers...)
	return append(out, Header{Name: HeaderName, Value: Directives})
}

// HeadersFrom converts CDP's map-shaped headers to the list shape, preserving nothing about order
// beyond what the caller gives us.
func HeadersFrom(pairs []Header) map[string]string {
	out := make(map[string]string, len(pairs))
	for _, pair := range pairs {
		out[pair.Name] = pair.Value
	}
	return out
}

// CarriesFence reports whether a header list already has the fence's policy on it. Used by the tests
// that assert every document response got one, and by the driver to avoid stacking duplicates on a
// response that passes through twice.
func CarriesFence(headers []Header) bool {
	for _, entry := range headers {
		if strings.EqualFold(entry.Name, HeaderName) && entry.Value == Directives {
			return true
		}
	}
	return false
}
