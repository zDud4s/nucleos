// §spec pilar-de-browser

package chrome

import (
	"context"
	"sync"
	"testing"
	"time"

	"nucleosbrowser/cdp"
	"nucleosbrowser/cdp/cdptest"
)

// TestAStartupWindowReportedWhileTheFenceIsArmedIsHeard. A browser whose window already exists
// reports it during Connect; missing that report makes the first Open wait out startupWindowWait.
func TestAStartupWindowReportedWhileTheFenceIsArmedIsHeard(t *testing.T) {
	before := startupWindowWait
	startupWindowWait = 10 * time.Second
	t.Cleanup(func() { startupWindowWait = before })

	fake, conn := dial(t)
	autoAttachOnCreate(fake)

	dispatched := make(chan struct{})
	var once sync.Once
	conn.OnEvent(func(event cdp.Event) {
		if event.Method == "Target.targetInfoChanged" {
			once.Do(func() { close(dispatched) })
		}
	})
	fake.Handle("Target.setAutoAttach", func(cdptest.Call) (any, error) {
		fake.Emit("", "Target.targetInfoChanged", map[string]any{
			"targetInfo": map[string]any{"targetId": "STARTUP", "type": "page"},
		})
		return map[string]any{}, nil
	})
	// Holds Connect until the report has been dispatched, so it cannot arrive late by luck.
	fake.Handle("Browser.setDownloadBehavior", func(cdptest.Call) (any, error) {
		select {
		case <-dispatched:
		case <-time.After(5 * time.Second):
		}
		return map[string]any{}, nil
	})

	began := time.Now()
	driver, err := Connect(context.Background(), conn, projectPolicy())
	if err != nil {
		t.Fatalf("connect: %v", err)
	}
	driver.readyWithin = 150 * time.Millisecond
	driver.idleGrace = 30 * time.Millisecond
	opened(t, driver)

	if took := time.Since(began); took > 5*time.Second {
		t.Fatalf("the first open took %v; the startup window's report was lost", took)
	}
}
