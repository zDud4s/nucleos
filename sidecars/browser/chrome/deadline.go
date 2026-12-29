// §spec browser-accoes-fiaveis

package chrome

import (
	"context"
	"encoding/json"
	"errors"
	"time"

	"nucleosbrowser/browser"
	"nucleosbrowser/cdp"
)

// An act has one deadline, shared by every browser call it makes, and below the núcleo's own call
// timeout: a stuck renderer has to come back as an answer the agent can read, not as a lost request.

// actDeadline is the total time one act may take.
const actDeadline = 30 * time.Second

const actTimeoutDetail = "the act did not finish in time; take a snapshot to see what happened, and if" +
	" that fails too, close this session and open another"

func (d *Driver) actLimit() time.Duration {
	if d.actWithin > 0 {
		return d.actWithin
	}
	return actDeadline
}

// gestures counts the calls of one act that touch the page, which is what `performed` is made of.
type gestures struct {
	sent, answered int
	// begin, when set, is told that the first gesture is about to be sent.
	begin func()
}

type gesturesKey struct{}

func withGestures(ctx context.Context, g *gestures) context.Context {
	return context.WithValue(ctx, gesturesKey{}, g)
}

func gesturesOf(ctx context.Context) *gestures {
	if g, ok := ctx.Value(gesturesKey{}).(*gestures); ok {
		return g
	}
	// Outside an act there is nobody to tell.
	return &gestures{}
}

func (g *gestures) performed() browser.Performed {
	switch {
	case g.sent == 0:
		return browser.PerformedNo
	case g.answered == g.sent:
		return browser.PerformedYes
	default:
		return browser.PerformedUnknown
	}
}

// gesture sends one call that acts on the page. An answer of either kind counts as answered; only
// silence leaves it unknown.
func (d *Driver) gesture(ctx context.Context, on cdp.SessionID, method string, params any) (json.RawMessage, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	count := gesturesOf(ctx)
	if count.sent == 0 && count.begin != nil {
		count.begin()
	}
	count.sent++
	result, err := d.conn.Call(ctx, on, method, params)
	var answered *cdp.ProtocolError
	if err == nil || errors.As(err, &answered) {
		count.answered++
	}
	return result, err
}
