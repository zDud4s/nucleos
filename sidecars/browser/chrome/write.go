package chrome

import (
	"context"
	"encoding/json"
	"strings"

	"nucleosbrowser/browser"
	"nucleosbrowser/cdp"
	"nucleosbrowser/fence"
)

// The write window: how "an act caused this" becomes something the fence can check.
//
// The fence sees requests, and an act is not a request: a form submission arrives at
// Fetch.requestPaused as a POST with nothing saying whether the agent pressed Send or the page
// submitted by itself. Without this window a write grant would be a blank cheque: hostile content
// inside a granted origin could submit that origin's forms with the agent doing nothing.
//
// The driver arms a window before a click or key press on something the reading showed, and the
// fence consults it. Three load-bearing properties:
//
//   - It lives exactly as long as the ACT: armed before the verb, disarmed when Act returns. No
//     timeout to tune; a form that submits after a debounce still lands inside it because the act
//     already waits for the page to react (see afterAct).
//   - It is CONSUMED: one submission per act.
//   - It carries the ORIGIN the act was on, so the fence can refuse a form aimed elsewhere.
//
// The origin comes from the page (location.href, asked in the same question that finds the form),
// not from the session's url: a form in a cross-site iframe is another origin. The answer goes
// through fence.WriteOriginOf, the same function the fence uses on the request, so both sides agree
// on what an origin is.

// writesRemembered bounds what one session accumulates before an act drains it.
//
// Same bound as the refusal ring; far harder to reach (one write per act, and an act drains them).
const writesRemembered = 64

// fieldsRemembered caps the NAMES kept from one form. browser.Write.FieldCount still reports the
// true total — see the field, and why it is a separate number rather than a length.
const fieldsRemembered = 32

// writeWindow is the permission one act opens: a single form submission, from this origin, for as
// long as the act lasts.
type writeWindow struct {
	// origin is the page's own, in fence.WriteOriginOf's shape.
	origin string
	// form is what the arming question learned, waiting for the two things only the request knows.
	form browser.Write
	// used is what makes it one submission and not a licence. Set under the driver's lock by
	// takeWrite, which is its only writer.
	used bool
}

// formQuestion asks an element which form it would submit, and what that form carries.
//
// A raw string, so there is no backtick anywhere inside it.
//
// `this.form` for any form control (also covers the `form` attribute, a control belonging to a form
// it is not inside); then `closest('form')` for everything else. The broad half is deliberate: many
// real submit controls are a div with a handler, and a rule that only knew <button> would refuse most
// forms. Known limitation: a control OUTSIDE every form that submits by script arms nothing and its
// submission is refused (the refusal says the page submitted this itself).
//
// It reads `name` and never `value` (see browser.Write). Unnamed controls are skipped because they
// are not submitted. Names are deduplicated (a radio group is one field) and the count counts
// distinct names.
//
// The 256 bounds the ANSWER (a pathological form must not become a megabyte of JSON); what the
// record keeps is fieldsRemembered, applied on the Go side. Two numbers, two jobs.
const formQuestion = `function() {
  const form = this.form
    || (this.tagName === 'FORM' ? this : (this.closest ? this.closest('form') : null));
  if (!form) { return ''; }
  const seen = [];
  for (const one of Array.from(form.elements || [])) {
    const name = one.name;
    if (!name || one.disabled) { continue; }
    const said = String(name).slice(0, 64);
    if (seen.indexOf(said) === -1) { seen.push(said); }
  }
  return JSON.stringify({
    href: location.href,
    fields: seen.slice(0, 256),
    count: seen.length
  });
}`

// formSeen is the arming question's answer.
type formSeen struct {
	Href   string   `json:"href"`
	Fields []string `json:"fields"`
	Count  int      `json:"count"`
}

// armWrite opens the window for one act, when the element it names is part of a form.
//
// It never fails the act. A page that cannot answer, an element in no form, or a location with no
// usable origin all leave the window shut: a following submission is refused and the agent told why.
// That is the safe direction; the alternative is a write nobody asked for.
//
// It costs one CDP round trip on every click and every press that names something, even on non-form
// elements. Deliberate: folding it into the click's aim question would not help presses and would
// make one function answer two unrelated questions.
func (d *Driver) armWrite(ctx context.Context, entry *session, on cdp.SessionID, objectID string, action browser.Action) {
	if objectID == "" {
		// A refless press sends its key wherever focus happens to be, and the page can move focus
		// between the reading and the key — so arming on it would mean the agent submitting a form
		// other than the one it believes it is on. The cost is smaller than it looks: a press WITH a
		// ref focuses the element first and then sends the key, so Enter in a search box or a chat
		// is still how a search or a message is sent.
		return
	}
	answer, err := d.callOnValue(ctx, on, objectID, formQuestion, "")
	if err != nil || answer == "" {
		return
	}
	var seen formSeen
	if err := json.Unmarshal([]byte(answer), &seen); err != nil {
		return
	}
	origin := fence.WriteOriginOf(seen.Href)
	if origin == "" {
		return
	}
	names := seen.Fields
	if len(names) > fieldsRemembered {
		names = names[:fieldsRemembered]
	}
	window := &writeWindow{
		origin: origin,
		form: browser.Write{
			Fields:     names,
			FieldCount: seen.Count,
			// Read HERE, at the moment the form is armed, and not when the request is answered. By
			// then the fence has bytes and no page: a multipart body says a file went, and only the
			// document doing the submitting knows what it was called.
			Files: d.attachedNames(ctx, on, objectID),
			Ref:   action.Ref,
			Verb:  string(action.Kind),
		},
	}
	d.mu.Lock()
	entry.mayWrite = window
	d.mu.Unlock()
}

// disarmWrite shuts the window. Called on every path out of an act, armed or not.
func (d *Driver) disarmWrite(entry *session) {
	d.mu.Lock()
	entry.mayWrite = nil
	d.mu.Unlock()
}

// armedWrite finds the window a paused request belongs to, without consuming it.
//
// By FRAME first, which is exact: a session's main frame id never changes, so it names one session.
// If a session matched, its answer is final whether or not it has a window open; falling through
// would credit another session's act for a request that provably belongs to this one.
//
// A form inside an IFRAME produces a request on the subframe's id, matching no session, so the
// second rule applies: the one session with a window armed for this exact origin. Same imprecision
// as a session-less block, bounded more tightly (window open only mid-act, origin and grant must match);
// worst case, two simultaneous acts on the same granted origin credit each other's submission.
// It is what makes forms in frames (most login forms) work at all.
//
// Ambiguity refuses: two sessions armed for the same origin has no right answer.
func (d *Driver) armedWrite(frame, origin string) (*session, *writeWindow) {
	d.mu.Lock()
	defer d.mu.Unlock()

	if frame != "" {
		for _, entry := range d.sessions {
			if entry.frameID != frame {
				continue
			}
			if entry.mayWrite != nil && !entry.mayWrite.used {
				return entry, entry.mayWrite
			}
			return nil, nil
		}
	}

	var found *session
	for _, entry := range d.sessions {
		if entry.mayWrite == nil || entry.mayWrite.used || entry.mayWrite.origin != origin {
			continue
		}
		if found != nil {
			return nil, nil
		}
		found = entry
	}
	if found == nil {
		return nil, nil
	}
	return found, found.mayWrite
}

// takeWrite consumes the window and writes down what left.
//
// Called only after the fence has ALLOWED the request: this record is what an agent actually did as
// the person. A stopped submission is a refusal, not a write; do not conflate them.
func (d *Driver) takeWrite(entry *session, window *writeWindow, method, url string) {
	d.mu.Lock()
	defer d.mu.Unlock()
	if entry == nil || window == nil || window.used {
		return
	}
	window.used = true

	record := window.form
	record.Origin = fence.WriteOriginOf(url)
	record.Method = strings.ToUpper(strings.TrimSpace(method))
	record.Action = whereItWent(url)

	entry.writes = append(entry.writes, record)
	if len(entry.writes) > writesRemembered {
		entry.writes = entry.writes[len(entry.writes)-writesRemembered:]
	}
}

// drainWrites hands an act everything this session has sent and has not yet reported.
//
// Drained so a write is reported once. One recorded after this act finished reaches the next act
// ("this act or the next", as with refusals), though the race barely exists here: the act already
// waits for the document the submission produces.
func (d *Driver) drainWrites(entry *session) []browser.Write {
	d.mu.Lock()
	defer d.mu.Unlock()
	if len(entry.writes) == 0 {
		return nil
	}
	drained := entry.writes
	entry.writes = nil
	return drained
}

// whereItWent is the submitted url with the query taken off.
//
// Dropped and not shortened: a form's action can carry a token (`?token=…`), and keeping it would
// put a credential in the núcleo's database. Origin and path remain.
func whereItWent(raw string) string {
	if cut := strings.IndexAny(raw, "?#"); cut >= 0 {
		return raw[:cut]
	}
	return raw
}
