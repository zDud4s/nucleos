// §spec pilar-de-browser

package chrome

import (
	"context"
	"encoding/json"
	"strings"
	"time"

	"nucleosbrowser/browser"
	"nucleosbrowser/cdp"
)

// This file answers the questions a page puts to a person, because there is no person here.
//
// # Why it has to exist
//
// `alert`, `confirm`, `prompt` and `beforeunload` BLOCK the renderer until answered. Chromium
// answers them itself, but not while a CDP client has the Page domain enabled (this driver enables
// it on every target): then the page waits on us. A click on a confirm() button otherwise never
// returns and every later call on the session dies the same way.
//
// # Why the answer is no
//
// Dismiss everything except beforeunload. Accepting a "Delete everything?" confirm is a DECISION
// taken on a person's behalf (the question is on a surface the adversary controls), and a page
// that acts on its own answer locally (client-side list, IndexedDB, draft) is not covered by the
// fence. beforeunload is accepted: it fires after the agent said `goto` or `back`, so dismissing it
// would silently cancel the act, and what it warns about is only losing typed input.
//
// # Why the agent is told
//
// A silently answered dialog is the page doing less than it meant to, like a CSP violation, so it
// goes on the reading; otherwise a declined confirmation looks like a broken button.
const (
	// dialogsRemembered caps how many of a document's questions a reading carries. A page can open
	// them in a loop, and an unbounded list would be the agent's context spent on one hostile page.
	dialogsRemembered = 5
	// dialogAnswerWithin bounds the answering call. Short: the renderer is frozen for exactly as long
	// as this takes, and a driver that hung here would be the bug it exists to fix.
	dialogAnswerWithin = 5 * time.Second
)

// The two answers, spelled out because the agent reads them.
const (
	dialogDismissed = "dismissed"
	dialogAccepted  = "accepted"
)

// onDialog answers a page's question and records what it was asked.
func (d *Driver) onDialog(event cdp.Event) {
	if event.Method != "Page.javascriptDialogOpening" {
		return
	}
	var opening struct {
		Type    string `json:"type"`
		Message string `json:"message"`
		Default string `json:"defaultPrompt"`
	}
	if err := json.Unmarshal(event.Params, &opening); err != nil {
		// Unparseable, and answering anyway is still better than not: the renderer is frozen and the
		// kind is only needed to choose between two answers. No is the safe one.
		opening.Type = ""
	}

	// While a person drives, the question is theirs: it becomes a prompt and the page waits for their
	// answer, or for the prompt's timeout. No CDP call is made here, so this goroutine goes on
	// answering the fence.
	if state := d.person.Load(); state != nil && state.page == event.Session {
		if d.visible {
			// A visible window: the person answers the native dialog there. Nothing to raise, and
			// nothing to answer on their behalf.
			return
		}
		on := event.Session
		raised := d.raisePrompt(state, on, browser.Prompt{
			Kind:          "dialog",
			DialogType:    strings.ToLower(strings.TrimSpace(opening.Type)),
			Message:       opening.Message,
			DefaultPrompt: opening.Default,
		}, func(ctx context.Context) {
			_, _ = d.conn.Call(ctx, on, "Page.handleJavaScriptDialog", map[string]any{"accept": false})
		})
		if raised {
			return
		}
	}

	accept := strings.EqualFold(strings.TrimSpace(opening.Type), "beforeunload")
	answer := dialogDismissed
	if accept {
		answer = dialogAccepted
	}

	// Synchronously, like onFetchPaused: the page is stopped until this call lands, so handing it to
	// a goroutine would only add the chance of it being dropped.
	ctx, cancel := context.WithTimeout(context.Background(), dialogAnswerWithin)
	defer cancel()
	_, err := d.conn.Call(ctx, event.Session, "Page.handleJavaScriptDialog", map[string]any{
		"accept": accept,
	})
	if err != nil {
		// Recorded all the same. A page still frozen is exactly the case where the agent most needs
		// to know a dialog is the reason, and the reading is the only place left to say it.
		answer = "unanswered"
	}

	d.recordDialog(event.Session, browser.Dialog{
		Kind:    strings.ToLower(strings.TrimSpace(opening.Type)),
		Message: strings.TrimSpace(opening.Message),
		Answer:  answer,
	})
}

// recordDialog puts the question on the session that was asked it.
func (d *Driver) recordDialog(on cdp.SessionID, asked browser.Dialog) {
	d.mu.Lock()
	defer d.mu.Unlock()
	owner, known := d.cdpToSession[on]
	if !known {
		return
	}
	entry, live := d.sessions[owner]
	if !live {
		return
	}
	// The acts keep their own tail: the document's list stops at its cap and is cleared with the
	// document, and an act has to report what it provoked either way.
	entry.answeredTotal++
	entry.answered = append(entry.answered, asked)
	if len(entry.answered) > dialogsRemembered {
		entry.answered = entry.answered[len(entry.answered)-dialogsRemembered:]
	}
	if len(entry.dialogs) >= dialogsRemembered {
		return
	}
	entry.dialogs = append(entry.dialogs, asked)
}

// answeredSince is the dialogs answered after the first `asked` of them, newest last.
func (d *Driver) answeredSince(entry *session, asked int) []browser.Dialog {
	d.mu.Lock()
	defer d.mu.Unlock()
	fresh := min(entry.answeredTotal-asked, len(entry.answered))
	if fresh <= 0 {
		return nil
	}
	return append([]browser.Dialog(nil), entry.answered[len(entry.answered)-fresh:]...)
}

// dialogsSoFar is what to put on a snapshot, or nothing when the page has asked nothing.
func (d *Driver) dialogsSoFar(entry *session) []browser.Dialog {
	d.mu.Lock()
	defer d.mu.Unlock()
	if len(entry.dialogs) == 0 {
		return nil
	}
	// Copied, because the caller builds a value that outlives the lock.
	out := make([]browser.Dialog, len(entry.dialogs))
	copy(out, entry.dialogs)
	return out
}
