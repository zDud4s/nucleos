// §spec pilar-de-browser

package chrome

import (
	"context"
	"encoding/json"
	"fmt"
	"net/url"
	"sort"
	"strings"

	"nucleosbrowser/browser"
	"nucleosbrowser/cdp"
)

// The verbs that are not a click.
//
// The snapshot hands out refs for `combobox`, `listbox`, `switch` and `slider`; showing an agent a
// control it cannot work is worse than hiding it (it reads whatever the page does next as the thing
// it asked for). These verbs operate them, plus the one that gets a page back after a wrong turn.
//
// All are consequence-free on their own (what a person does with a mouse and keyboard); the fence
// still answers for what the page does about it.

// keystroke is one key as CDP wants it spelled.
type keystroke struct {
	key  string
	code string
	vk   int
	// text is what the key inserts, for the keys that insert something. Enter carries a carriage
	// return and Tab a tab, and a form that submits on Enter needs the key event to carry it.
	text string
}

// pressable is the closed set of keys, and it carries NO modifiers.
//
// Deliberately: Ctrl+S is a download and Ctrl+P a dialog, and neither survives the "nothing an act
// does can leave this machine" rule. What is left is what a form needs: submit, move, correct,
// dismiss.
var pressable = map[string]keystroke{
	"enter":      {key: "Enter", code: "Enter", vk: 13, text: "\r"},
	"tab":        {key: "Tab", code: "Tab", vk: 9, text: "\t"},
	"escape":     {key: "Escape", code: "Escape", vk: 27},
	"backspace":  {key: "Backspace", code: "Backspace", vk: 8},
	"delete":     {key: "Delete", code: "Delete", vk: 46},
	"arrowup":    {key: "ArrowUp", code: "ArrowUp", vk: 38},
	"arrowdown":  {key: "ArrowDown", code: "ArrowDown", vk: 40},
	"arrowleft":  {key: "ArrowLeft", code: "ArrowLeft", vk: 37},
	"arrowright": {key: "ArrowRight", code: "ArrowRight", vk: 39},
	"home":       {key: "Home", code: "Home", vk: 36},
	"end":        {key: "End", code: "End", vk: 35},
	"pageup":     {key: "PageUp", code: "PageUp", vk: 33},
	"pagedown":   {key: "PageDown", code: "PageDown", vk: 34},
}

// pressableNames lists the set for a refusal to quote, so an agent that guessed a key name is told
// what it could have said instead of only that it was wrong.
func pressableNames() string {
	names := make([]string, 0, len(pressable))
	for _, stroke := range pressable {
		names = append(names, stroke.key)
	}
	sort.Strings(names)
	return strings.Join(names, ", ")
}

// press sends one key, to the focused element or to a named one.
func (d *Driver) press(ctx context.Context, entry *session, on cdp.SessionID, objectID, name string, arm func()) (*browser.Refusal, error) {
	stroke, ok := pressable[strings.ToLower(strings.TrimSpace(name))]
	if !ok {
		return &browser.Refusal{
			Consequence: browser.ConsequenceNotApplicable,
			Detail:      fmt.Sprintf("no key called %q; this browser presses one of: %s", name, pressableNames()),
			Next:        browser.NextNone,
		}, nil
	}

	if objectID != "" {
		if err := d.callOn(ctx, on, objectID, "function() { this.focus(); }"); err != nil {
			return nil, err
		}
	}

	// After the focus step and before any key: the keys go to whatever has focus now.
	if refusal := d.panelFocusGuard(ctx, entry, browser.ActionPress, on); refusal != nil {
		return refusal, nil
	}
	arm()
	return nil, d.keyStroke(ctx, on, stroke)
}

// keyStroke sends one key down and up to whatever has focus. Its caller has already asked the guards.
func (d *Driver) keyStroke(ctx context.Context, on cdp.SessionID, stroke keystroke) error {
	down := map[string]any{
		"type":                  "keyDown",
		"key":                   stroke.key,
		"code":                  stroke.code,
		"windowsVirtualKeyCode": stroke.vk,
		"nativeVirtualKeyCode":  stroke.vk,
	}
	if stroke.text != "" {
		down["text"] = stroke.text
	} else {
		// rawKeyDown for the keys that insert nothing. A keyDown with no text still gets a `keypress`
		// synthesised by some builds, which is a character a page did not receive from a person.
		down["type"] = "rawKeyDown"
	}
	if _, err := d.gesture(ctx, on, "Input.dispatchKeyEvent", down); err != nil {
		return err
	}
	_, err := d.gesture(ctx, on, "Input.dispatchKeyEvent", map[string]any{
		"type":                  "keyUp",
		"key":                   stroke.key,
		"code":                  stroke.code,
		"windowsVirtualKeyCode": stroke.vk,
		"nativeVirtualKeyCode":  stroke.vk,
	})
	return err
}

// chooseScript picks an option by what a person would call it, and tells the caller what happened.
//
// It matches on the label, the trimmed text and the value, since a snapshot shows one of them. A
// disabled option, its own or through its optgroup, is never chosen. Only a verdict comes back.
const chooseScript = `function(want) {
	if (this.tagName !== 'SELECT') { return 'not-a-select:' + this.tagName.toLowerCase(); }
	const options = Array.from(this.options);
	const named = options.filter(o =>
		o.label === want || o.text.trim() === want || o.value === want);
	if (named.length === 0) { return 'no-such-option'; }
	const found = named.find(o => !o.matches(':disabled'));
	if (!found) { return 'disabled-option'; }
	this.value = found.value;
	this.dispatchEvent(new Event('input', {bubbles: true}));
	this.dispatchEvent(new Event('change', {bubbles: true}));
	const now = this.selectedOptions[0];
	const held = now && (now.label === want || now.text.trim() === want || now.value === want);
	return held ? 'ok' : 'ok-differs';
}`

// choose sets a dropdown to one of its options.
//
// It sets the value and fires input and change rather than clicking the control open: a native
// dropdown's list is drawn by the OS and there is nothing in a headless page to click. An ARIA
// dropdown built out of divs is not a SELECT and is refused as such; the click verb handles those.
//
// The second return says whether the option that was asked for is still the selected one after the
// page's handlers ran.
func (d *Driver) choose(ctx context.Context, on cdp.SessionID, objectID, want string) (*browser.Refusal, *bool, error) {
	count := gesturesOf(ctx)
	before := *count
	outcome, err := readReturned(d.gesture(ctx, on, "Runtime.callFunctionOn",
		callValueParams(objectID, chooseScript, want)))
	if err != nil {
		return nil, nil, err
	}
	chose := outcome == "ok" || outcome == "ok-differs"
	if !chose {
		// The script looked and chose nothing, so nothing was done to the page.
		*count = before
	}
	switch {
	case chose:
		matches := outcome == "ok"
		return nil, &matches, nil
	case strings.HasPrefix(outcome, "not-a-select:"):
		// The tag is the page's to choose, so it is not repeated.
		return &browser.Refusal{
			Consequence: browser.ConsequenceNotApplicable,
			Detail:      "that is not a dropdown; open it with a click and pick from what appears",
		}, nil, nil
	case outcome == "no-such-option":
		// The options are the page's text, so they are not listed here.
		return &browser.Refusal{
			Consequence: browser.ConsequenceNotApplicable,
			Detail: fmt.Sprintf("no option called %q; take a snapshot to see what the dropdown offers",
				want),
		}, nil, nil
	case outcome == "disabled-option":
		return &browser.Refusal{
			Consequence: browser.ConsequenceNotApplicable,
			Detail:      "that option is disabled; something on the page has to enable it first",
		}, nil, nil
	default:
		return nil, nil, fmt.Errorf("chrome: the page answered %q to a select", outcome)
	}
}

// scrollPage moves the whole page, for the content that is not there until it is scrolled to.
//
// Distinct from scrolling an element into view, which needs a ref already in a snapshot; this
// reaches lists that load as they go.
func (d *Driver) scrollPage(ctx context.Context, on cdp.SessionID, direction string) (*browser.Refusal, error) {
	var expression string
	switch strings.ToLower(strings.TrimSpace(direction)) {
	case "", "down":
		expression = "window.scrollBy(0, Math.round(window.innerHeight * 0.9))"
	case "up":
		expression = "window.scrollBy(0, -Math.round(window.innerHeight * 0.9))"
	case "top":
		expression = "window.scrollTo(0, 0)"
	case "bottom":
		expression = "window.scrollTo(0, document.documentElement.scrollHeight)"
	default:
		return &browser.Refusal{
			Consequence: browser.ConsequenceNotApplicable,
			Detail:      fmt.Sprintf("no direction called %q; a page scrolls down, up, top or bottom", direction),
			Next:        browser.NextNone,
		}, nil
	}
	result, err := d.gesture(ctx, on, "Runtime.evaluate", map[string]any{
		"expression":    expression,
		"returnByValue": true,
	})
	if err != nil {
		return nil, err
	}
	return nil, threw(result)
}

// goBack returns to the previous page in this session's history.
//
// The navigation goes through the fence like any other, so this grants nothing: every history entry
// is a document the fence already admitted for this profile.
func (d *Driver) goBack(ctx context.Context, entry *session) (*browser.Refusal, error) {
	d.mu.Lock()
	on := entry.cdp
	d.mu.Unlock()

	result, err := d.conn.Call(ctx, on, "Page.getNavigationHistory", nil)
	if err != nil {
		return nil, fmt.Errorf("reading the history: %w", err)
	}
	var history struct {
		CurrentIndex int `json:"currentIndex"`
		Entries      []struct {
			ID int64 `json:"id"`
		} `json:"entries"`
	}
	if err := json.Unmarshal(result, &history); err != nil {
		return nil, err
	}
	if history.CurrentIndex <= 0 || history.CurrentIndex >= len(history.Entries) {
		return &browser.Refusal{
			Consequence: browser.ConsequenceNotApplicable,
			Detail:      "there is nowhere to go back to; this is the first page of this session",
			Next:        browser.NextNone,
		}, nil
	}
	_, err = d.gesture(ctx, on, "Page.navigateToHistoryEntry", map[string]any{
		"entryId": history.Entries[history.CurrentIndex-1].ID,
	})
	return nil, err
}

// callOnValue runs a function on an element and reads back what it returned.
func (d *Driver) callOnValue(ctx context.Context, on cdp.SessionID, objectID, function, argument string) (string, error) {
	return readReturned(d.conn.Call(ctx, on, "Runtime.callFunctionOn",
		callValueParams(objectID, function, argument)))
}

func callValueParams(objectID, function, argument string) map[string]any {
	return map[string]any{
		"objectId":            objectID,
		"functionDeclaration": function,
		"arguments":           []map[string]any{{"value": argument}},
		"returnByValue":       true,
		"awaitPromise":        true,
	}
}

// readReturned is the string a Runtime call returned; an exception is an error, not an empty answer.
func readReturned(result json.RawMessage, err error) (string, error) {
	if err != nil {
		return "", err
	}
	if err := threw(result); err != nil {
		return "", err
	}
	var payload struct {
		Result struct {
			Value string `json:"value"`
		} `json:"result"`
	}
	if err := json.Unmarshal(result, &payload); err != nil {
		return "", err
	}
	return payload.Result.Value, nil
}

// goTo follows a url in the session that is already open.
//
// The scheme check is load-bearing: this verb takes an address from the agent, whose context is
// full of text a page put there. The fence answers for http and https, but `file:` reads the disk
// and `data:` is a document out of thin air, and NEITHER goes through the interception. They are
// refused here, before the navigation.
//
// Relative urls resolve against the page, as they appear in text the agent reads ("see
// /docs/setup"); reassembling an origin by hand is easily got wrong toward somebody else's host.
func (d *Driver) goTo(ctx context.Context, entry *session, raw string) (*browser.Refusal, error) {
	wanted := strings.TrimSpace(raw)
	if wanted == "" {
		return &browser.Refusal{
			Consequence: browser.ConsequenceNotApplicable,
			Detail:      "goto needs a url to go to",
			Next:        browser.NextNone,
		}, nil
	}

	d.mu.Lock()
	on, id, here := entry.cdp, entry.id, entry.final
	d.mu.Unlock()

	parsed, err := url.Parse(wanted)
	if err != nil {
		return &browser.Refusal{
			Consequence: browser.ConsequenceScheme,
			Detail:      fmt.Sprintf("%q is not a url", wanted),
			Next:        browser.NextNone,
		}, nil
	}
	if !parsed.IsAbs() {
		base, baseErr := url.Parse(here)
		if baseErr != nil || !base.IsAbs() {
			return &browser.Refusal{
				Consequence: browser.ConsequenceNotApplicable,
				Detail:      fmt.Sprintf("%q is relative and this session has no page to resolve it against", wanted),
				Next:        browser.NextNone,
			}, nil
		}
		parsed = base.ResolveReference(parsed)
	}
	if scheme := strings.ToLower(parsed.Scheme); scheme != "http" && scheme != "https" {
		return &browser.Refusal{
			Consequence: browser.ConsequenceScheme,
			Detail:      fmt.Sprintf("%s: is not a scheme this browser follows; http and https are", scheme),
			Next:        browser.NextNone,
		}, nil
	}

	// Counted before, so a refusal the fence raises while the navigation is in flight belongs to
	// this act and not to the next one.
	before := d.refusalCount()

	result, err := d.gesture(ctx, on, "Page.navigate", map[string]any{"url": parsed.String()})
	if err != nil {
		return nil, fmt.Errorf("navigating: %w", err)
	}
	var outcome struct {
		ErrorText string `json:"errorText"`
	}
	if err := json.Unmarshal(result, &outcome); err != nil {
		return nil, err
	}
	if outcome.ErrorText != "" {
		if d.refusalFor(ctx, id, before) != nil {
			// The fence stopped it, and Act reports that in the fence's own vocabulary; saying
			// nothing here lets the one answer through.
			return nil, nil
		}
		return &browser.Refusal{
			Consequence: browser.ConsequenceNotApplicable,
			Detail:      loadFailure(outcome.ErrorText),
			Next:        browser.NextSnapshot,
		}, nil
	}
	return nil, nil
}

// loadFailure says why an address did not load, with Chromium's own name for it and nothing else.
func loadFailure(errorText string) string {
	if name := browser.LoadFailed(errorText).Name; name != "" {
		return "the address did not load: " + name
	}
	return "the address did not load"
}
