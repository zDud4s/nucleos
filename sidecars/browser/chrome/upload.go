package chrome

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"unicode"

	"nucleosbrowser/browser"
	"nucleosbrowser/cdp"
)

// attachMost bounds what one upload may carry.
//
// A megabyte; the number matters less than having one. The contents arrive through a tool call, so
// anything near this size got there by a loop, and the bound stops a page talking an agent into
// filling a disk.
const attachMost = 1 << 20

// attachNameMost is how long a filename may be. Well under every filesystem's limit, and long enough
// for anything a person would recognise.
const attachNameMost = 128

// fileInputQuestion asks the page what it is being asked to attach to.
//
// Asked of the PAGE before anything is written, not assumed from the ref's role: the accessibility
// tree says what a control is FOR, and `DOM.setFileInputFiles` needs what it IS. Setting files on a
// styled textbox fails as an opaque CDP error.
const fileInputQuestion = `function() {
  if (this.tagName !== 'INPUT') { return 'not-a-file-input:' + this.tagName.toLowerCase(); }
  const kind = (this.type || '').toLowerCase();
  if (kind !== 'file') { return 'not-a-file-input:input type=' + kind; }
  if (this.disabled) { return 'disabled'; }
  return 'ok';
}`

// attach puts a file the agent wrote onto a file input.
//
// The order is the point: ask the page what the element is, validate the name, write the bytes, then
// tell Chromium. Every refusal happens before anything reaches a disk.
func (d *Driver) attach(ctx context.Context, entry *session, on cdp.SessionID, objectID string, action browser.Action) (*browser.Refusal, error) {
	outcome, err := d.callOnValue(ctx, on, objectID, fileInputQuestion, "")
	if err != nil {
		return nil, err
	}
	switch {
	case outcome == "ok":
	case outcome == "disabled":
		return &browser.Refusal{
			Consequence: browser.ConsequenceNotApplicable,
			Detail:      "that file input is disabled; something on the page has to enable it first",
		}, nil
	case strings.HasPrefix(outcome, "not-a-file-input:"):
		return &browser.Refusal{
			Consequence: browser.ConsequenceNotApplicable,
			// Named as a tag rather than with an article, because the tag can BE "a" ("that is a
			// a, not a file input"). Angle brackets also pair it with `<input type=file>`.
			Detail: fmt.Sprintf("that ref names <%s>, not a file input; upload attaches to <input type=file>",
				knownElement(strings.TrimPrefix(outcome, "not-a-file-input:"))),
		}, nil
	default:
		return nil, fmt.Errorf("chrome: the page answered %q to an upload", outcome)
	}

	if refusal := checkAttachment(action); refusal != nil {
		return refusal, nil
	}

	path, err := d.writeAttachment(entry, action)
	if err != nil {
		return nil, err
	}

	_, err = d.gesture(ctx, on, "DOM.setFileInputFiles", map[string]any{
		"objectId": objectID,
		"files":    []string{path},
	})
	if err != nil {
		return nil, fmt.Errorf("attaching %s: %w", action.Filename, err)
	}
	return nil, nil
}

// checkAttachment refuses everything about an upload that can be judged without touching a disk.
//
// The name is checked as a NAME and never resolved as a path: refusing `../x` means never having to
// decide what it refers to. Each clause is a separate refusal on purpose, so the message tells the
// agent what to send instead.
func checkAttachment(action browser.Action) *browser.Refusal {
	name := strings.TrimSpace(action.Filename)
	switch {
	case name == "":
		return notApplicable("upload needs a filename to send the file under")
	case len(name) > attachNameMost:
		return notApplicable(fmt.Sprintf("that filename is %d characters and the most is %d",
			len(name), attachNameMost))
	case strings.ContainsAny(name, `/\`):
		return notApplicable(fmt.Sprintf(
			"%q has a directory in it; upload takes a NAME and chooses where the file goes itself", name))
	case strings.Contains(name, ".."):
		return notApplicable(fmt.Sprintf("%q has .. in it, and a filename does not", name))
	case strings.Contains(name, ":"):
		// Windows reads `name:stream` as an alternate data stream and `C:` as a drive. Neither is a
		// filename anywhere, so this refuses on every platform rather than only where it would bite.
		return notApplicable(fmt.Sprintf("%q has a colon in it, and a filename does not", name))
	case name == "." || strings.HasPrefix(name, "."):
		// A leading dot is not dangerous; it is a name nobody meant. Refusing it keeps the reported
		// filename something a person reading the record can recognise.
		return notApplicable(fmt.Sprintf("%q starts with a dot; give the file a name a person would read", name))
	case strings.IndexFunc(name, isUnprintable) >= 0:
		return notApplicable("that filename has a control character in it")
	case len(action.Text) > attachMost:
		return notApplicable(fmt.Sprintf("that file is %d bytes and the most one upload carries is %d",
			len(action.Text), attachMost))
	}
	return nil
}

func isUnprintable(r rune) bool {
	return r < 0x20 || r == 0x7f || !unicode.IsPrint(r)
}

func notApplicable(detail string) *browser.Refusal {
	// The agent's own request is what is wrong, so there is nothing on the page to go and look at.
	return &browser.Refusal{Consequence: browser.ConsequenceNotApplicable, Detail: detail, Next: browser.NextNone}
}

// knownElement is what a refusal may call an element. A tag name is the page's to invent, so only the
// ordinary ones are repeated.
func knownElement(answer string) string {
	switch answer {
	case "a", "button", "div", "span", "label", "img", "p", "li", "form", "select", "textarea",
		"input type=text", "input type=password", "input type=email", "input type=number",
		"input type=search", "input type=tel", "input type=url", "input type=submit",
		"input type=button", "input type=checkbox", "input type=radio", "input type=date":
		return answer
	}
	return "another element"
}

// writeAttachment puts the contents somewhere Chromium can read them.
//
// One directory per SESSION, outliving the act on purpose: Chromium reads the file when the form is
// SUBMITTED, a later act than the attach. Deleting it early would submit an empty attachment that
// reports success. `Close` removes it.
func (d *Driver) writeAttachment(entry *session, action browser.Action) (string, error) {
	d.mu.Lock()
	dir := entry.attachDir
	d.mu.Unlock()

	if dir == "" {
		made, err := os.MkdirTemp("", "nucleos-attach-")
		if err != nil {
			return "", fmt.Errorf("making room for the attachment: %w", err)
		}
		d.mu.Lock()
		// Checked again under the lock: two acts on one session do not run at once today, and a
		// directory leaked because that changed is a directory nobody ever finds.
		if entry.attachDir == "" {
			entry.attachDir = made
		}
		dir = entry.attachDir
		d.mu.Unlock()
		if dir != made {
			_ = os.RemoveAll(made)
		}
	}

	path := filepath.Join(dir, strings.TrimSpace(action.Filename))
	if err := os.WriteFile(path, []byte(action.Text), 0o600); err != nil {
		return "", fmt.Errorf("writing the attachment: %w", err)
	}
	return path, nil
}

// forgetAttachments removes what a session wrote. Errors are swallowed: this runs while a session is
// going away, and a temp directory that will not delete is not a reason to fail closing a browser.
func (d *Driver) forgetAttachments(entry *session) {
	d.mu.Lock()
	dir := entry.attachDir
	entry.attachDir = ""
	d.mu.Unlock()
	if dir != "" {
		_ = os.RemoveAll(dir)
	}
}

// attachedTo reports what files are currently sitting on the forms of one document, by NAME.
//
// Read at the moment a form is armed, so the record can say a file went with it. Names only: file
// contents must never be written down (same reason as field values, only more so).
const attachedQuestion = `function() {
  const form = this.form
    || (this.tagName === 'FORM' ? this : (this.closest ? this.closest('form') : null));
  if (!form) { return '[]'; }
  const names = [];
  for (const one of Array.from(form.elements || [])) {
    if (!one || (one.type || '').toLowerCase() !== 'file') { continue; }
    for (const file of Array.from(one.files || [])) {
      names.push(String(file.name).slice(0, 128));
    }
  }
  return JSON.stringify(names.slice(0, 16));
}`

// attachedNames asks one element's form what it is carrying.
func (d *Driver) attachedNames(ctx context.Context, on cdp.SessionID, objectID string) []string {
	answer, err := d.callOnValue(ctx, on, objectID, attachedQuestion, "")
	if err != nil || answer == "" {
		return nil
	}
	var names []string
	if err := json.Unmarshal([]byte(answer), &names); err != nil {
		return nil
	}
	return names
}
