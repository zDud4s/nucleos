// §spec browser-accoes-fiaveis

package chrome

import (
	"context"

	"nucleosbrowser/cdp"
)

// personAtWindow reports whether a person is driving a window they can see.
func (d *Driver) personAtWindow() bool {
	d.mu.Lock()
	defer d.mu.Unlock()
	return d.visible && d.person.Load() != nil
}

// keepForPerson lets a person's new window run, with the panel armed while it is still paused, and
// remembers it for EndPerson to close.
func (d *Driver) keepForPerson(ctx context.Context, target string, on cdp.SessionID, waiting bool) {
	d.mu.Lock()
	d.personTargets[target] = on
	d.mu.Unlock()
	if _, err := d.conn.Call(ctx, on, "Runtime.enable", nil); err == nil {
		d.armPanel(ctx, on)
	}
	if waiting {
		_, _ = d.conn.Call(ctx, on, "Runtime.runIfWaitingForDebugger", nil)
	}
}
