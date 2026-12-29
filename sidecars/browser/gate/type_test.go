//go:build browsergate

// §spec browser-accoes-fiaveis

package gate_test

import (
	"bytes"
	"encoding/json"
	"log"
	"strings"
	"sync"
	"testing"

	"nucleosbrowser/browser"
)

func init() {
	// The name field is controlled: the page keeps its own copy and writes it back on every input.
	// What the heading says is what the page believes the field holds.
	checksPages["/typed-fields"] = `<input aria-label="Name" value="before"
			oninput="state = this.value; this.value = state; hit('name=[' + state + ']')">
		<input type=number aria-label="Quantity" value="7" oninput="hit('quantity=[' + this.value + ']')">
		<div contenteditable role=textbox aria-label="Note" oninput="hit('note=[' + this.innerText + ']')">old note</div>
		<input aria-label="Fixed" value="kept" readonly oninput="hit('fixed')">
		<script>var state = '';</script>`

	checksPages["/password"] = `<input type=password aria-label="Password" oninput="hit('length ' + this.value.length)">`
}

// held wants the act done, the field to hold the text, and the page to say so.
func (c *checking) held(result browser.ActResult, says string) {
	c.t.Helper()
	c.done(result)
	if result.FieldMatches == nil || !*result.FieldMatches {
		c.t.Errorf("field_matches is not true after writing %q", says)
	}
	c.hit(says)
}

// TestTypeReplacesTheField. Typing is not appending: what was there, typed or served with the page,
// is gone, and typing nothing empties the field.
func TestTypeReplacesTheField(t *testing.T) {
	c := checkingOn(t, "/typed-fields")
	first := c.read(browser.SnapshotRequest{})
	name := refFor(t, first, "Name")

	c.held(c.act(browser.ActionType, name, "ada"), "name=[ada]")
	c.held(c.act(browser.ActionType, name, "bob"), "name=[bob]")
	c.held(c.act(browser.ActionType, name, ""), "name=[]")
	c.held(c.act(browser.ActionType, refFor(t, first, "Quantity"), "42"), "quantity=[42]")
	c.held(c.act(browser.ActionType, refFor(t, first, "Note"), "new note"), "note=[new note]")

	c.refused(c.act(browser.ActionType, refFor(t, first, "Fixed"), "gone"), browser.ConsequenceNotApplicable)
	// The last thing the page heard is still the note: the refusal wrote nowhere.
	c.hit("note=[new note]")
}

// TestTypedPasswordsAreNeverEchoed. The result, the reading afterwards and the log are all seen by
// somebody other than the page.
func TestTypedPasswordsAreNeverEchoed(t *testing.T) {
	const secret = "correct-horse-battery"

	var mu sync.Mutex
	var logged bytes.Buffer
	previous := log.Writer()
	log.SetOutput(writerFunc(func(p []byte) (int, error) {
		mu.Lock()
		defer mu.Unlock()
		return logged.Write(p)
	}))
	t.Cleanup(func() { log.SetOutput(previous) })

	c := checkingOn(t, "/password")
	result := c.act(browser.ActionType, refFor(t, c.read(browser.SnapshotRequest{}), "Password"), secret)
	// The length says the field took it, without the page repeating it.
	c.held(result, "length 21")

	answered, err := json.Marshal(result)
	if err != nil {
		t.Fatalf("result: %v", err)
	}
	reading, err := json.Marshal(c.read(browser.SnapshotRequest{}))
	if err != nil {
		t.Fatalf("snapshot: %v", err)
	}
	mu.Lock()
	defer mu.Unlock()
	for where, text := range map[string]string{"result": string(answered), "snapshot": string(reading), "log": logged.String()} {
		if strings.Contains(text, secret) {
			t.Errorf("the typed password appears in the %s", where)
		}
	}
}

type writerFunc func([]byte) (int, error)

func (f writerFunc) Write(p []byte) (int, error) { return f(p) }
