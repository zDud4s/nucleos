package chrome

import (
	"context"
	"fmt"
	"strings"

	"nucleosbrowser/browser"
)

// This file holds what is asked about a ref BEFORE any gesture: is it still what the agent was
// shown, and does it take input at all.

// unchanged refuses a ref whose node differs in role or name from what the agent was given for it. A
// page reuses nodes: the button that read "Delete Alice" reads "Delete Bob" a moment later, and the
// ref still resolves. Compared against what was EMITTED, never against what was merely collected,
// and against role and name only: a value or a state changing is the page working.
func (d *Driver) unchanged(ctx context.Context, entry *session, key nodeKey, ref string) (*browser.Refusal, error) {
	d.mu.Lock()
	shown, emitted := entry.emitted[ref]
	d.mu.Unlock()
	if !emitted {
		return &browser.Refusal{
			Consequence: browser.ConsequenceStaleRef,
			Detail: fmt.Sprintf("ref %q was never shown to you, so what it names is not known; take a new"+
				" snapshot, with `find` if the list was cut", ref),
		}, nil
	}
	now, err := d.readDocument(ctx, key.session)
	if err != nil {
		return nil, err
	}
	for _, node := range now.nodes {
		if node.BackendDOMNodeID == key.backend && !node.Ignored &&
			node.Role.Value == shown.Role && strings.TrimSpace(node.Name.Value) == shown.Name {
			return nil, nil
		}
	}
	return &browser.Refusal{
		Consequence: browser.ConsequenceStaleRef,
		Detail: fmt.Sprintf("ref %q no longer names what the last snapshot showed; take a new snapshot,"+
			" with `find` if the list was cut", ref),
	}, nil
}

// takesInput says which verbs a disabled control must not receive. Scrolling to one is harmless.
func takesInput(kind browser.ActionKind) bool {
	switch kind {
	case browser.ActionClick, browser.ActionType, browser.ActionSelect, browser.ActionUpload,
		browser.ActionPress:
		return true
	}
	return false
}

// disabledTest answers whether an element is disabled, by itself or by anything it sits in, shadow
// hosts included. A disabled fieldset does not disable what is in its first legend.
const disabledTest = `(el) => {
  for (let node = el; node; node = node.parentNode || node.host) {
    if (!node.matches) { continue; }
    if (node.getAttribute('aria-disabled') === 'true') { return true; }
    if (!node.matches(':disabled')) { continue; }
    if (node !== el && node.tagName === 'FIELDSET') {
      const legend = node.querySelector(':scope > legend');
      if (legend && legend.contains(el)) { continue; }
    }
    return true;
  }
  return false;
}`

const disabledQuestion = `function() { return (` + disabledTest + `)(this) ? 'disabled' : 'enabled'; }`

func disabledRefusal() *browser.Refusal {
	return &browser.Refusal{
		Consequence: browser.ConsequenceNotApplicable,
		Detail: "that element is disabled, so it takes no click and no input; something on the page has" +
			" to enable it first",
	}
}
