// §spec pilar-de-browser

// Package browser is the contract for driving a real browser, and nothing else.
//
// It contains no CDP, no Chrome, and no process management: whatever sits behind Driver implements
// it, and everything above is tested against Fake.
//
// # Two properties that are not type-hygiene
//
// OpenRequest carries a Placement, and the agent never fills it in. The agent chooses WHAT to look
// at; the núcleo chooses WHERE it happens and attaches that decision on the way through. The field
// is filled downstream of the agent, not absent: with nowhere to put the decision, the núcleo could
// not transmit it.
//
// ActResult separates Done from Refused. A refusal by the fence is an ANSWER, not a failure: if it
// arrived as an error it would be indistinguishable from a crashed browser, and the agent would
// retry the one thing it must not.
package browser

import (
	"context"
	"errors"

	"nucleosbrowser/profile"
)

// SessionID identifies one browsing session for its lifetime.
type SessionID string

// Mode is who is holding the wheel. There are exactly two, deliberately: a hidden rendering state is
// forbidden, so a session is either headless-and-agent-driven or visible-and-person-driven.
//
// A session whose wheel has been ASKED for is already ModeHuman, before any window exists: the
// handover kills one process and starts another, and an act in that gap would land on a page the
// person is about to inherit.
type Mode string

const (
	// ModeAgent is headless, fenced, and consequence-free.
	ModeAgent Mode = "agent"
	// ModeHuman is a real window, with a person in front of it and no fence.
	ModeHuman Mode = "human"
)

// Placement is the núcleo's answer to "as whom": which profile this session runs in, and what that
// profile is allowed to load.
//
// The two travel together because they are one decision: a profile without its site list is a
// browser holding the owner's logins and no rule about where they may be sent, and a site list
// without its profile is a rule nothing enforces.
//
// Origins is empty for an ephemeral profile, and must be: a list there would be silently ignored,
// and fence.Policy refuses that rather than accept a security control that does nothing.
type Placement struct {
	Profile profile.Ref `json:"profile"`
	Origins []string    `json:"origins,omitempty"`
	// Writable are the origins this profile may SUBMIT A FORM to. A second list rather than a flag
	// on the first because reading a site and acting as the person on it are different permissions.
	// Empty for an ephemeral profile: a throwaway has no login to submit a form AS.
	Writable []string `json:"writable,omitempty"`
	// LocalOrigins are the loopback origins ("http://localhost:5173") this profile may reach on THIS
	// machine, chosen by the person and sent by the núcleo. Empty means none. They fill
	// fence.Policy.Loopback in both Policy and EmbeddedPolicy; a non-loopback entry fails validation.
	LocalOrigins []string `json:"local_origins,omitempty"`
	// ForbiddenPorts are loopback ports no listing can open: the daemon's HTTP port, every sidecar's
	// port and the shell's CDP ports. A request to one is refused as ConsequenceLoopback BEFORE
	// LocalOrigins is consulted, even when the origin is listed.
	ForbiddenPorts []int `json:"forbidden_ports,omitempty"`
	// Visible runs the session's browser headful but still fenced. The núcleo decides it, from the
	// panel's choice; never the agent.
	Visible bool `json:"visible,omitempty"`
}

// OpenRequest asks for a session on a URL, in the profile the núcleo chose.
type OpenRequest struct {
	URL string `json:"url"`
	// Placement is filled by the núcleo, never by the agent. See the package comment.
	Placement Placement `json:"placement"`
}

// Session is what a caller gets back. RequestedURL and FinalURL are both reported because the trust
// decision is a conjunction over the two: a redirect that lands somewhere else is the case the
// allowlist exists for.
// Refusal is non-nil when the fence stopped the navigation this session was opened for. The session
// was then closed again (Closed) and holds no slot. It is a value and not an error for the same
// reason ActResult separates the two.
type Session struct {
	ID           SessionID `json:"id"`
	Mode         Mode      `json:"mode"`
	RequestedURL string    `json:"requested_url"`
	FinalURL     string    `json:"final_url"`
	Title        string    `json:"title"`
	Refusal      *Refusal  `json:"refusal,omitempty"`
	// StillLoading says the page had not finished arriving when this answer was produced. Opening
	// waits for it, but the wait is bounded, and when the bound is reached the agent is TOLD rather
	// than handed a silence that looks like readiness.
	StillLoading bool `json:"still_loading,omitempty"`
	// Status is the HTTP status the PAGE came back with, and 0 when nothing said.
	//
	// A 404 or an empty 500 reads as an ordinary page, so without it an agent concludes the thing is
	// not there rather than that the request failed. Zero means NOTHING SAID, never "fine": a document
	// restored from the back-forward cache, or an about: url, produces no response for the fence to
	// see, and inventing a 200 for those would rebuild the same trap.
	Status int `json:"status,omitempty"`
	// Closed says the session named here was closed again before the answer: a refused open.
	Closed bool `json:"closed,omitempty"`
}

// Element is one thing on the page the agent may refer to.
//
// Ref is a stable handle minted by the driver ("e5"), not a CSS selector: selectors break on a class
// rename and invite the agent to synthesise one for an element it never saw. A ref can only name
// something that was actually in a snapshot.
type Element struct {
	// Ref is what an act names. Empty on prose: nothing in the action set does anything to a
	// paragraph. Scrolling reaches text by its nearest heading, which does have one.
	Ref  string `json:"ref,omitempty"`
	Role string `json:"role"`
	// Name is what it is called, and on a `text` element it is what it SAYS. One field because prose
	// and controls interleave in document order, and separate lists would lose which paragraph
	// belongs to which button.
	Name string `json:"name"`
	// Value is what is IN it — the characters in a textbox, the number on a slider. Without it an
	// agent that types cannot read back what it typed.
	Value string `json:"value,omitempty"`
	// State is the handful of accessibility properties that change what an act would MEAN, and only
	// those: `checked`/`unchecked`/`mixed`, `disabled`, `expanded`/`collapsed`, `selected`,
	// `required`, `focused`. Both halves of the booleans are spelled out, because an absent `checked`
	// is indistinguishable from an element that has no checked state at all.
	//
	// `focused` is here because `press` with no ref sends its key to whatever has focus.
	State []string `json:"state,omitempty"`
	// URL is where a link goes. A link that opens in a tab is refused and the way onward is `goto`,
	// which needs an address.
	//
	// Shortened to a path when it points at the page's own origin (`goto` resolves a relative url
	// against the page anyway); a link elsewhere carries its whole address.
	URL string `json:"url,omitempty"`
}

// SnapshotRequest is what to read and how much of it: every field answers a question about cost,
// since a reading of a whole long page can be most of a turn.
type SnapshotRequest struct {
	// ChangesOnly asks for what moved since the last snapshot of this session instead of the whole
	// page. The same reading, filtered — never a different one.
	ChangesOnly bool
	// TextFrom resumes prose at a character offset, which is what makes truncation survivable: a
	// snapshot that says it was cut needs a verb that reaches the rest, and scrolling does not move
	// the budget. Pass back the TextNext of the previous snapshot.
	TextFrom int
	// ControlsFrom resumes the actionable elements, counted rather than measured. A separate cursor
	// on purpose: prose and controls fail differently, and bounding them together would let a long
	// article cost a page its buttons.
	ControlsFrom int
	// Find keeps only the lines that say this, matched case-insensitively against a control's role,
	// name and value and against a paragraph's or a row's text.
	//
	// Paging makes a long page READABLE at a cost proportional to the page; Find makes it usable
	// without carrying two thousand links to find one. It filters what is REPORTED and never what is
	// read: refs are still minted for everything, so an earlier snapshot's refs are not turned stale.
	Find string
}

// Blocked is what the page tried to do for itself and the fence stopped, since this document loaded.
//
// A count and the most recent one, rather than the list: the list is unbounded (a page that polls
// produces one every second), and after the first the agent knows what it needs.
type Blocked struct {
	Count       int         `json:"count"`
	Consequence Consequence `json:"consequence"`
	Detail      string      `json:"detail,omitempty"`
}

// Snapshot is the accessibility view of a page: what is there, what it is called, and what it says.
type Snapshot struct {
	SessionID SessionID `json:"session_id"`
	URL       string    `json:"url"`
	Title     string    `json:"title"`
	Elements  []Element `json:"elements"`
	// Truncated says the text budget ran out and the page continues past the last element here.
	// Said rather than implied: an agent that cannot tell a short page from a cut-off one will
	// conclude the rest does not exist.
	Truncated bool `json:"truncated,omitempty"`
	// TextNext is where the prose stopped, and is what to pass as TextFrom to read on. Set only when
	// Truncated is, so its presence is the offer and its absence means there is nothing left.
	TextNext int `json:"text_next,omitempty"`
	// ControlsNext is the same offer for the actionable elements. Controls are never dropped for
	// prose, but on a directory listing with two thousand links that meant a snapshot with no bound
	// at all, so they are paged too.
	ControlsNext int `json:"controls_next,omitempty"`
	// Gone lists refs that were in the previous snapshot and are not on the page now. Only filled on
	// a changes-only read: a partial snapshot cannot say an element is gone by silence.
	Gone []string `json:"gone,omitempty"`
	// Partial says this snapshot is not the whole page — the difference since the last one, or what
	// matched a Find — so an agent does not read a short list as a short page.
	Partial bool `json:"partial,omitempty"`
	// Blocked is the fence's third layer speaking. The CSP stops things inside the renderer, where
	// no request is ever made and the other two layers have nothing to report.
	Blocked *Blocked `json:"blocked,omitempty"`
	// Unread is what is ON the page that the accessibility tree cannot express (a canvas, a chart, a
	// map, a PDF viewer). It does not make the content readable; it makes the ABSENCE legible, so an
	// agent does not conclude "there is nothing here".
	Unread []Unread `json:"unread,omitempty"`
	// StillLoading has the same meaning here as on Session. There is no `wait` verb, deliberately,
	// so the reading itself carries whether the page has settled and the agent can take another.
	StillLoading bool `json:"still_loading,omitempty"`
	// Dialogs are the questions this page put to a PERSON, and the answers it was given instead.
	//
	// alert, confirm, prompt and beforeunload freeze the renderer until something answers them, and
	// that something is this driver, which answers no. Without this the agent reads a page where its
	// click did nothing and concludes the button is broken. On the reading rather than on the act,
	// for the same reason Blocked is: the act did happen.
	Dialogs []Dialog `json:"dialogs,omitempty"`
	// Status has the same meaning as on Session; a click or a goto replaces the document without
	// producing a new Session, so a reading is the only place it can arrive.
	Status int `json:"status,omitempty"`
	// Overlay names what lies over the page and can be dealt with first. Nil when nothing does.
	Overlay *Overlay `json:"overlay,omitempty"`
}

// Overlay is the refs that belong to a layer drawn over the page.
type Overlay struct {
	Refs []string `json:"refs"`
}

// Unread is one kind of thing on the page that the accessibility tree does not carry: a kind and a
// count, not a list, since there is nothing to act on.
type Unread struct {
	Kind  string `json:"kind"`
	Count int    `json:"count"`
}

// Dialog is one question the page asked a person, and the answer the driver gave on their behalf.
//
// Answer is "dismissed" for everything but beforeunload, which is "accepted" — see chrome/dialog.go
// for why those two and not one rule. "unanswered" means the answer itself failed to land, which is
// the one case where the page may still be frozen.
type Dialog struct {
	Kind    string `json:"kind"`
	Message string `json:"message,omitempty"`
	Answer  string `json:"answer"`
}

// ActionKind is the verb. The set is small and closed on purpose (consequence-free): every member is
// something a person could do with a mouse and a keyboard and that cannot, on its own, leave the
// machine.
type ActionKind string

const (
	ActionClick  ActionKind = "click"
	ActionType   ActionKind = "type"
	ActionScroll ActionKind = "scroll"
	// ActionSelect chooses an option in a dropdown. The snapshot hands out refs for `combobox` and
	// `listbox`, so a control it shows needs a verb that operates it.
	ActionSelect ActionKind = "select"
	// ActionPress sends one key to whatever has focus. Typing uses Input.insertText, which is what a
	// paste does and fires no keydown at all, so Enter-to-submit needs this. The key set is closed
	// and carries no modifiers, because Ctrl+S is a download and Ctrl+P is a dialog, and neither is
	// consequence-free.
	ActionPress ActionKind = "press"
	// ActionBack returns to the previous page. Back can only reach a document this session already
	// loaded, and the fence already admitted every one of those.
	ActionBack ActionKind = "back"
	// ActionGoto follows a url in the session that is already open, without a SECOND session (and a
	// fresh profile decision).
	//
	// It grants nothing a link does not: the fence's allowlist answers for it exactly as for a link,
	// and the scheme is checked here as well because file: and data: are not requests the
	// interception sees.
	ActionGoto ActionKind = "goto"
	// ActionUpload attaches a file to an `<input type=file>` — and the file is one the AGENT WROTE,
	// never one it named on this disk. Text is the contents and Filename is what the site is told it
	// is called; nothing here takes a path, and there is deliberately no way to say one.
	//
	// # Why it carries contents rather than a path
	//
	// A path needs a bounded folder, and every bound is either unreachable or wrong. The reachable
	// one, the files folder, holds files nothing on this surface can READ (`list_files` returns
	// names), so an upload from there would let an agent send out contents it cannot itself see.
	// Carrying the contents leaves no folder to escape, no path to canonicalise, no symlink to chase,
	// and no new channel: anything an agent can put in Text it could already have typed with
	// ActionType.
	//
	// It cannot attach a file the owner already has; that needs a folder a browsing turn can reach,
	// which is a separate decision.
	ActionUpload ActionKind = "upload"
)

// Action is one attempt to touch the page.
type Action struct {
	Kind ActionKind `json:"kind"`
	// Ref names the element, and is required for click, type, select and upload. Scroll takes one to
	// bring an element into view and takes none to move the page itself; press takes one to focus
	// before the key and takes none to send it wherever focus already is; back never takes one.
	Ref string `json:"ref"`
	// Text is the verb's argument: the characters for type, the option's label for select, the key's
	// name for press, the direction for a page scroll, the url for goto, and the file's CONTENTS for
	// upload.
	Text string `json:"text,omitempty"`
	// Filename is upload's second argument: what the file is called. A separate field because a
	// convention for splitting one string is what a page's words could learn to exploit.
	//
	// A NAME and never a path. It is validated as one before anything touches a disk, because it
	// becomes a real filename: see chrome/upload.go.
	Filename string `json:"filename,omitempty"`
}

// Outcome is the shape of an ActResult.
type Outcome string

const (
	OutcomeDone    Outcome = "done"
	OutcomeRefused Outcome = "refused"
)

// Consequence names WHY an act did not happen. Mostly that is the fence; two of them are not, and
// they are values rather than errors because they are the same KIND of answer — the act did not
// occur, the agent is told plainly why, and it can carry on.
//
// It is a closed vocabulary rather than a message because the núcleo has to tell these apart
// without reading prose, and a string assembled at the refusal site could be influenced by a page.
type Consequence string

const (
	// ConsequenceMethod — anything that is not GET or HEAD.
	ConsequenceMethod Consequence = "non-get-method"
	// ConsequenceForm — a form submission with a method that has a consequence. The same rule as
	// ConsequenceMethod with a better name: a non-GET that produces a DOCUMENT is a form in all but
	// name.
	//
	// A GET form is a document GET, like a link to action?fields, and goes through under the fence's
	// ordinary navigation rules. A POST leaves only when five things hold at once: it produces a
	// document, it goes back to the origin the page is on, that origin has a WRITE grant a person
	// gave at the login, and an act on something the reading showed caused it. Short of all five this
	// is the consequence, and the detail says WHICH failed, because each has a different next move.
	// See fence/policy.go's decideWrite and chrome/write.go.
	ConsequenceForm Consequence = "form-submission"
	// ConsequenceChannel — a channel that is not HTTP(S): WebSocket, WebRTC.
	ConsequenceChannel Consequence = "non-http-channel"
	// ConsequenceServiceWorker — code that would stay in the profile. Named apart because it is the
	// only refusal whose damage OUTLIVES the session: a registered worker runs after the page closes
	// and survives the headless→headful→headless cycle.
	ConsequenceServiceWorker Consequence = "service-worker"
	// ConsequenceDownload — a GET that would write to disk.
	ConsequenceDownload Consequence = "download"
	// ConsequenceNewTarget — a popup or new tab.
	ConsequenceNewTarget Consequence = "new-target"
	// ConsequenceScheme — data:, blob:, javascript: (contained by CSP, not cancellable).
	ConsequenceScheme Consequence = "schemeless-navigation"
	// ConsequenceOffAllowlist — a document from a host the profile does not admit.
	ConsequenceOffAllowlist Consequence = "off-allowlist"
	// ConsequenceWheelRequested — the agent asked for the wheel, so it no longer has it. Refused and
	// NOT queued, and refused from the REQUEST rather than from the window opening: the handover
	// kills one process and starts another, which is not atomic, and an act landing in that gap would
	// touch a page the person is about to inherit.
	ConsequenceWheelRequested Consequence = "wheel-requested"
	// ConsequenceLoopback — this machine's own services. Separate from off-allowlist because it is
	// the only refusal aimed at US: the núcleo's HTTP API and the sidecars live on loopback behind a
	// bearer token, and agent mode is launched with --proxy-bypass-list=<-loopback> so that the
	// fence sees loopback at all rather than letting the page reach it directly.
	ConsequenceLoopback Consequence = "loopback"
	// ConsequenceStaleRef — the ref names nothing in the current snapshot. Not a fence refusal: the
	// page moved, and the right next move is a fresh snapshot.
	ConsequenceStaleRef Consequence = "stale-ref"
	// ConsequenceNotApplicable — the verb does not apply here: a select on something that is not a
	// dropdown, a key outside the closed set, a back with nothing behind it. Also not the fence.
	ConsequenceNotApplicable Consequence = "not-applicable"
	// ConsequencePageRequest — the page tried to make a request of its OWN, without navigating:
	// fetch, XHR, EventSource, a beacon. The fence allows none (`connect-src 'none'`).
	//
	// It arrives on a snapshot rather than on an act, because the failure is one of READING: a page
	// that fills itself from an API reads as an empty shell.
	ConsequencePageRequest Consequence = "page-request"
	// ConsequenceActTimeout — the act ran past its deadline. It may or may not have happened; see
	// ActResult.Performed.
	ConsequenceActTimeout Consequence = "act-timeout"
	// ConsequenceSiteDenied — the owner said no to a navigation from their tab. The núcleo's to raise.
	ConsequenceSiteDenied Consequence = "site_denied"
)

// Performed says whether the gesture reached the browser.
type Performed string

const (
	// PerformedNo — no gesture call was sent (a mouse move is not a gesture).
	PerformedNo Performed = "no"
	// PerformedYes — every gesture call was answered.
	PerformedYes Performed = "yes"
	// PerformedUnknown — some gesture call was sent and never answered.
	PerformedUnknown Performed = "unknown"
)

// Next is what the agent should do after a refusal. A closed vocabulary.
type Next string

const (
	NextSnapshot Next = "snapshot"
	NextGoto     Next = "goto"
	NextHandoff  Next = "handoff"
	NextNone     Next = "none"
)

// NextFor is the next step of a consequence when the place refusing has nothing more precise to say.
func NextFor(consequence Consequence) Next {
	switch consequence {
	case ConsequencePersonDriving, ConsequenceWheelRequested, ConsequenceSiteDenied:
		return NextNone
	case ConsequenceDownload:
		return NextHandoff
	default:
		return NextSnapshot
	}
}

// Stopped is something the fence stopped that is not the reason for the refusal.
type Stopped struct {
	Consequence Consequence `json:"consequence"`
	Method      string      `json:"method,omitempty"`
	URL         string      `json:"url,omitempty"`
	// Attribution is "during" or "previous-act".
	Attribution string `json:"attribution"`
}

// Refusal is a refusal by the fence: a named consequence, and a detail for the human reading a log.
type Refusal struct {
	Consequence Consequence `json:"consequence"`
	Detail      string      `json:"detail,omitempty"`
	// Next is what to do about it. On an act result it is always filled.
	Next Next `json:"next,omitempty"`
	// Origin is the loopback origin a ConsequenceLoopback refusal stopped ("http://localhost:5173"),
	// structured so the núcleo can open a decision for exactly that origin without parsing Detail.
	// Empty for every other consequence.
	Origin string `json:"origin,omitempty"`
}

// ActResult is the answer to an Act. Exactly one of the two states is meaningful, and Refusal is
// non-nil precisely when Outcome is OutcomeRefused — see Valid.
type ActResult struct {
	Outcome Outcome  `json:"outcome"`
	Refusal *Refusal `json:"refusal,omitempty"`
	// Performed is always sent: whether the gesture reached the browser.
	Performed Performed `json:"performed"`
	// Stopped is what the fence stopped that is not the refusal's reason; at most five.
	Stopped []Stopped `json:"stopped,omitempty"`
	// Dialogs are the questions the page asked during this act and the driver answered.
	Dialogs []Dialog `json:"dialogs,omitempty"`
	// FieldMatches says, on a done type or select, whether the field holds what was asked for. The
	// value itself is never sent.
	FieldMatches *bool `json:"field_matches,omitempty"`
	// Navigated says the act replaced the document, so every ref the agent is holding names
	// something that is gone; without it the next act resolves against a document that no longer
	// exists.
	Navigated bool `json:"navigated,omitempty"`
	// URL is where the page ended up, filled only when the act moved it (otherwise a snapshot
	// already carries it).
	URL string `json:"url,omitempty"`
	// StillLoading has the same meaning as on Session, for the page this act navigated to.
	StillLoading bool `json:"still_loading,omitempty"`
	// Writes are the form submissions this act actually sent — the ones the fence LET THROUGH. A
	// submission the fence refused is a Refusal and not a Write, or the record of what an agent did
	// as the person would include things it did not do.
	//
	// Reported on the act because it is the only place that knows both halves: the sidecar saw the
	// request leave, and the núcleo has the session row to file it against.
	Writes []Write `json:"writes,omitempty"`
}

// Write is one form submission that left this machine, as much of it as is safe to keep.
//
// # What is here, and what is deliberately not
//
// The names of the fields and how many there were. Never the VALUES: a form carries a password, a
// token, a private message, and a record of them would turn the núcleo's database into a place
// where credentials come to rest. The price is that knowing something was submitted to a reply form
// does not say what the reply said.
//
// It exists because supervision has to be possible AFTERWARDS, given that the agent works alone
// inside the grant.
type Write struct {
	// Origin is where it went, in the shape the grant is written in.
	Origin string `json:"origin"`
	// Action is the form's action as the page resolved it, and Method what it was submitted with.
	// Together they tie this row to something a person can see on the page.
	Action string `json:"action"`
	Method string `json:"method"`
	// Fields are the NAMES of what was submitted, in document order. Only named fields: a control
	// with no name sends nothing.
	Fields []string `json:"fields,omitempty"`
	// FieldCount is how many there were in total, which is not len(Fields) when a long form is
	// truncated.
	FieldCount int `json:"field_count"`
	// Ref and Verb are the act that caused it — the fifth condition of the write rule, written down
	// so a row can be read back against the snapshot that produced it.
	Ref  string `json:"ref,omitempty"`
	Verb string `json:"verb,omitempty"`
	// Files are the NAMES of the attachments this submission carried, and never their contents (the
	// same rule as Fields, for a sharper reason).
	Files []string `json:"files,omitempty"`
}

// Valid reports whether an ActResult is internally consistent. A driver that returns a refusal with
// no consequence, or a "done" carrying one, has a bug that would otherwise surface as the agent
// being told nothing at all.
func (r ActResult) Valid() bool {
	switch r.Outcome {
	case OutcomeDone:
		return r.Refusal == nil
	case OutcomeRefused:
		return r.Refusal != nil && r.Refusal.Consequence != ""
	default:
		return false
	}
}

// Refused builds a refusal result for a refusal that came before any gesture, with the next step the
// consequence implies.
func Refused(consequence Consequence, detail string) ActResult {
	return ActResult{
		Outcome:   OutcomeRefused,
		Performed: PerformedNo,
		Refusal:   &Refusal{Consequence: consequence, Detail: detail, Next: NextFor(consequence)},
	}
}

// Done builds a successful result.
func Done() ActResult { return ActResult{Outcome: OutcomeDone, Performed: PerformedYes} }

// HandoffTicket is the driver's half of passing the wheel: the session is ready to be shown to a
// person. The núcleo turns this into a proposal; the driver does not decide that a human's
// attention gets spent, it only reports that the session can take one.
type HandoffTicket struct {
	SessionID SessionID `json:"session_id"`
	Mode      Mode      `json:"mode"`
	URL       string    `json:"url"`
	Reason    string    `json:"reason"`
}

// ErrFenceNotAttached: "if the interceptor is not attached, the tab does not navigate." A driver
// returns it rather than opening an unfenced session. It is separate from every other error because
// an absent fence is indistinguishable, from the outside, from an open one.
var ErrFenceNotAttached = errors.New("browser: fence is not attached, refusing to navigate")

// ErrNoSuchSession is returned for an unknown or already-closed SessionID.
var ErrNoSuchSession = errors.New("browser: no such session")

// ErrNotInstalled means the pinned Chromium is not on disk yet.
//
// It is a state and not a fault: the download happens when the pillar is activated and retries on
// its own. Callers answer "unavailable WITH THE REASON", not 501 (501 would say this build does not
// browse). The wrapped text names the revision and the path.
var ErrNotInstalled = errors.New("browser: the pinned chromium is not installed")

// ErrUnsupported is returned by a driver that cannot do something the contract allows.
var ErrUnsupported = errors.New("browser: unsupported by this driver")

// ErrTooManySessions is the session ceiling. A browser is hundreds of megabytes and a GPU consumer
// competing with the local model, so this refuses rather than degrades.
//
// Defined here, not in `pool`, like `ErrPersonIsDriving`: `serve` translates what comes out of a
// `Driver`, and a sentinel it cannot name falls into the default arm and loses its text. Wrapped
// with the counts by whoever returns it.
var ErrTooManySessions = errors.New("browser: too many sessions open")

// ErrVisibilityConflict is returned when a profile's browser is running in the other visibility
// (headless vs visible) and still has sessions: a visible browser is exclusive on its profile.
var ErrVisibilityConflict = errors.New("browser: this profile's browser is in use in the other visibility")

// LookResult is one annotated picture of the page: what a person would see, with the agent's own
// refs drawn on top of it.
//
// The labels ARE the refs, not a second numbering. An agent that can see still cannot click at a
// coordinate, because no verb takes one; the picture only helps find the ref worth acting on when
// the accessibility tree does not say enough (a canvas, a chart, a sprite icon).
type LookResult struct {
	// Image is the picture, base64 for the JSON hop, and MIME says what it is.
	Image string `json:"image"`
	MIME  string `json:"mime"`
	// Labels are the refs actually DRAWN, a smaller set than the refs the session knows: an element
	// scrolled out of the viewport, or collapsed to nothing, gets no label. Reported so the
	// difference is stated, not inferred from an image.
	Labels []string `json:"labels,omitempty"`
	// Width and Height are the picture's own, after any reduction, so an agent that cannot read a
	// label knows the picture was shrunk.
	Width  int `json:"width"`
	Height int `json:"height"`
}

// Driver is the seam. Seven verbs plus the annotated picture.
type Driver interface {
	// Open starts a session. It MUST fail with ErrFenceNotAttached rather than navigate without
	// the fence in place, in agent mode.
	Open(ctx context.Context, req OpenRequest) (Session, error)
	// Snapshot returns the accessibility view. Cheap enough to call between every action, and the
	// request says which part of it is wanted — see SnapshotRequest.
	Snapshot(ctx context.Context, id SessionID, req SnapshotRequest) (Snapshot, error)
	// Act performs one action. A fence refusal is a value, not an error.
	Act(ctx context.Context, id SessionID, action Action) (ActResult, error)
	// Screenshot returns PNG bytes, for a person to look at.
	Screenshot(ctx context.Context, id SessionID) ([]byte, error)
	// Look returns the annotated picture, for the AGENT to look at. Distinct from Screenshot in
	// audience and therefore in everything else: this one is labelled, viewport-only, lossy and
	// bounded, because it is paid for in an agent's context rather than in a person's window.
	Look(ctx context.Context, id SessionID) (LookResult, error)
	// Handoff prepares the session to be driven by a person.
	Handoff(ctx context.Context, id SessionID, reason string) (HandoffTicket, error)
	// Close ends the session and releases its profile. It is the only verb here that reads nothing
	// from the page, which is why it is the only ReadsOwn tool of the set.
	Close(ctx context.Context, id SessionID) error
	// Name identifies the driver in logs and in the health readout.
	Name() string
}
