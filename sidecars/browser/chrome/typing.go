// §spec browser-accoes-fiaveis
package chrome

import (
	"context"
	"fmt"

	"nucleosbrowser/browser"
	"nucleosbrowser/cdp"
)

// prepareTypingScript makes a field ready to have its content replaced: it says why nothing may be
// written, or focuses the field and selects everything in it. It writes nothing.
//
// The list of input types is closed. A date, a range or a colour takes no typed text, and inserting
// into one would land wherever the browser felt like.
const prepareTypingScript = `function() {
	const field = this.tagName === 'INPUT' || this.tagName === 'TEXTAREA';
	if (this.tagName === 'INPUT') {
		if (!['text', 'search', 'url', 'tel', 'email', 'password', 'number'].includes(this.type)) {
			return 'not-editable';
		}
	} else if (!field && this.isContentEditable !== true) {
		return 'not-editable';
	}
	if (field && this.readOnly) { return 'read-only'; }
	this.focus();
	const at = this.getRootNode().activeElement;
	if (!at || (at !== this && !this.contains(at))) { return 'no-focus'; }
	if (field) {
		this.select();
		return 'ready';
	}
	const range = this.ownerDocument.createRange();
	range.selectNodeContents(this);
	const selection = this.ownerDocument.getSelection();
	selection.removeAllRanges();
	selection.addRange(range);
	return 'ready';
}`

// heldScript compares what the field holds with what was asked for. Only the verdict comes back: the
// field may be a password, and its value has no business leaving the page.
const heldScript = `function(want) {
	const text = want.replace(/\r\n?/g, '\n');
	if (this.tagName === 'INPUT' || this.tagName === 'TEXTAREA') {
		return this.value === text ? 'match' : 'differ';
	}
	const held = this.innerText;
	return held === text || held === text + '\n' ? 'match' : 'differ';
}`

// typeInto replaces the content of a field with text.
//
// The text appears in no error, detail or log line. The second return says whether the field holds it
// afterwards, and is nil when that could not be read.
func (d *Driver) typeInto(ctx context.Context, entry *session, on cdp.SessionID, objectID, text string) (*browser.Refusal, *bool, error) {
	ready, err := d.callOnValue(ctx, on, objectID, prepareTypingScript, "")
	if err != nil {
		return nil, nil, err
	}
	var why string
	switch ready {
	case "ready":
	case "not-editable":
		why = "that does not take typed text; pick a text field from a new snapshot"
	case "read-only":
		why = "that field is read-only"
	case "no-focus":
		why = "that field did not take focus, so nothing was typed"
	default:
		// The answer is the page's to shape, so it is not repeated.
		return nil, nil, fmt.Errorf("chrome: the page gave no usable answer before typing")
	}
	if why != "" {
		return &browser.Refusal{Consequence: browser.ConsequenceNotApplicable, Detail: why}, nil, nil
	}
	// The text lands where focus is now, so this is asked after the focus step and before the write.
	if refusal := d.panelFocusGuard(ctx, entry, browser.ActionType, on); refusal != nil {
		return refusal, nil, nil
	}
	if text == "" {
		// An empty insert leaves the selection as it was; deleting it is what empties the field.
		err = d.keyStroke(ctx, on, pressable["delete"])
	} else {
		// Input.insertText rather than synthesising key events: it is what a paste does, it does not
		// need a keymap, and it cannot accidentally send a modifier combination.
		_, err = d.gesture(ctx, on, "Input.insertText", map[string]any{"text": text})
	}
	if err != nil {
		return nil, nil, err
	}
	// The write has happened: a page that left or replaced the field must not turn it into an error.
	held, err := d.callOnValue(ctx, on, objectID, heldScript, text)
	if err != nil || (held != "match" && held != "differ") {
		return nil, nil, nil
	}
	matches := held == "match"
	return nil, &matches, nil
}
