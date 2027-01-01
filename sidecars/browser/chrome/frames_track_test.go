package chrome

import (
	"testing"
	"time"
)

func TestASameProcessFrameBelongsToItsSession(t *testing.T) {
	_, driver, id := attributed(t)
	page := driver.sessions[id].cdp
	owns := func() bool {
		owner, isMain := driver.sessionOfFrame("CHILD")
		return owner == id && !isMain
	}
	send := func(method, reason string) {
		driver.onFrameTree(frameEvent(page, method, reason))
	}

	send("Page.frameAttached", "")
	if !owns() {
		t.Fatal("the child frame has no session")
	}
	send("Page.frameDetached", "swap")
	if !owns() {
		t.Fatal("a frame that moved process was forgotten")
	}
	send("Page.frameDetached", "remove")
	if owns() {
		t.Fatal("a removed frame is still mapped")
	}

	// And the driver subscribes to it.
	fake, driver, id := attributed(t)
	fake.Emit(string(driver.sessions[id].cdp), "Page.frameAttached", map[string]any{"frameId": "CHILD"})
	for deadline := time.Now().Add(2 * time.Second); ; time.Sleep(5 * time.Millisecond) {
		if owner, _ := driver.sessionOfFrame("CHILD"); owner == id {
			return
		}
		if time.Now().After(deadline) {
			t.Fatal("Page.frameAttached is not handled")
		}
	}
}
