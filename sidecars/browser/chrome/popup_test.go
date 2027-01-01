package chrome

import (
	"testing"
	"time"
)

func attachPage(fake interface{ Emit(string, string, any) }, target, opener string) {
	fake.Emit("", "Target.attachedToTarget", map[string]any{
		"sessionId":          "S" + target,
		"targetInfo":         map[string]any{"targetId": target, "type": "page", "openerId": opener},
		"waitingForDebugger": true,
	})
}

func TestANoopenerPopupInAVisibleAgentWindowIsClosed(t *testing.T) {
	fake, driver, _ := attributed(t)
	driver.mu.Lock()
	driver.visible = true
	driver.mu.Unlock()

	attachPage(fake, "POP", "")
	waitForCall(t, fake, "Target.closeTarget")
}

func TestAnEmbeddedPopupWithAnOpenerIsNotClosed(t *testing.T) {
	fake, driver, _ := attributed(t)
	driver.embedded = true
	before := len(callsTo(fake, "Target.closeTarget"))

	attachPage(fake, "POP", "T1")
	for deadline := time.Now().Add(2 * time.Second); ; time.Sleep(5 * time.Millisecond) {
		resumed := false
		for _, call := range callsTo(fake, "Runtime.runIfWaitingForDebugger") {
			resumed = resumed || call.Session == "SPOP"
		}
		if resumed {
			break
		}
		if time.Now().After(deadline) {
			t.Fatal("the popup was never resumed")
		}
	}
	if len(callsTo(fake, "Target.closeTarget")) != before {
		t.Fatal("an embedded driver closed a tab")
	}
}
