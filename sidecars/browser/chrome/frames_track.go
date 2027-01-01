// §spec browser-accoes-fiaveis

package chrome

import (
	"encoding/json"

	"nucleosbrowser/cdp"
)

// A frame that runs in its parent's process is no target, so its id is learned from the page. It goes
// where an out-of-process frame's id goes, in d.targets, which is where a paused request is traced.
func (d *Driver) onFrameTree(event cdp.Event) {
	if event.Method != "Page.frameAttached" && event.Method != "Page.frameDetached" {
		return
	}
	var params struct {
		FrameID string `json:"frameId"`
		Reason  string `json:"reason"`
	}
	if err := json.Unmarshal(event.Params, &params); err != nil || params.FrameID == "" {
		return
	}
	d.mu.Lock()
	defer d.mu.Unlock()
	owner, known := d.cdpToSession[event.Session]
	if !known {
		return
	}
	switch {
	case event.Method == "Page.frameAttached":
		d.targets[params.FrameID] = owner
	// "swap" is the frame moving to another process, not leaving.
	case params.Reason != "swap" && d.targets[params.FrameID] == owner:
		delete(d.targets, params.FrameID)
	}
}
