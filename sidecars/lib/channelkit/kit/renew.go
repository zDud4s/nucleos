package kit

import (
	"bytes"
	"context"
	"io"
	"net/http"
	"strconv"
	"sync"
	"time"

	"nucleoschannelkit/backoff"
	"nucleoschannelkit/contract"
)

// RenewInterval is how often a lease is renewed.
const RenewInterval = 30 * time.Second

// Renewer keeps the lease of in-flight actions alive.
type Renewer struct {
	client *Client
}

// NewRenewer builds a Renewer over c; it paces itself on c's clock.
func NewRenewer(c *Client) *Renewer { return &Renewer{client: c} }

// Start begins renewing the lease of action id every RenewInterval
// (POST /channels/{channel}/outbox/{id}/renew) until ctx ends, Stop is called, or the
// core says the action is no longer leased (Lost). The renewals carry no lease
// generation; see StartWithGeneration.
func (r *Renewer) Start(ctx context.Context, id uint64) *Lease {
	return r.StartWithGeneration(ctx, id, nil)
}

// StartWithGeneration is Start with the lease generation the renewals echo
// (contract 1.2). generation is called before each renewal, so a redelivery that
// raised the generation meanwhile is followed; nil, or a zero result (a 1.0/1.1
// core handed out none), sends the renewal without one. The core answers 409
// not_leased to a renewal of a superseded generation, and the lease is then lost.
func (r *Renewer) StartWithGeneration(ctx context.Context, id uint64, generation func() uint64) *Lease {
	lctx, cancel := context.WithCancel(ctx)
	l := &Lease{r: r, id: id, generation: generation, ctx: lctx, cancel: cancel}
	l.mu.Lock()
	l.startLocked()
	l.mu.Unlock()
	return l
}

// Lease is a running renewal of one action.
type Lease struct {
	r      *Renewer
	id     uint64
	ctx    context.Context
	cancel context.CancelFunc
	wg     sync.WaitGroup

	// generation yields the lease generation to echo; nil sends none.
	generation func() uint64

	mu      sync.Mutex
	active  bool
	stopped bool
	// resumed: Resume was called since the last renewal was sent. A refusal of that
	// renewal is then about the lease before the redelivery, not the current one.
	resumed bool
	lost    chan struct{}
}

// Lost returns a channel closed when renewal stopped because the core no longer leases
// the action (409 not_leased, or a rejected renewal). After Resume it returns a fresh
// channel, so read it again.
func (l *Lease) Lost() <-chan struct{} {
	l.mu.Lock()
	defer l.mu.Unlock()
	return l.lost
}

// Resume restarts renewal after Lost (for an action redelivered while still in flight).
// While renewal is active it starts nothing, but a renewal already on its way whose
// refusal arrives later no longer ends it: the redelivery leased the action afresh. It
// does nothing after Stop or cancellation of the context.
func (l *Lease) Resume() {
	l.mu.Lock()
	defer l.mu.Unlock()
	if l.stopped || l.ctx.Err() != nil {
		return
	}
	if l.active {
		l.resumed = true
		return
	}
	l.startLocked()
}

// Stop ends renewal and blocks until the goroutine has exited.
func (l *Lease) Stop() {
	l.mu.Lock()
	l.stopped = true
	l.mu.Unlock()
	l.cancel()
	l.wg.Wait()
}

// startLocked launches the renewal goroutine; the caller holds l.mu.
func (l *Lease) startLocked() {
	l.lost = make(chan struct{})
	l.active = true
	l.resumed = false
	l.wg.Add(1)
	go l.run(l.lost)
}

func (l *Lease) run(lost chan struct{}) {
	defer l.wg.Done()
	clk := l.r.client.clock
	for {
		if !backoff.Sleep(l.ctx, clk, RenewInterval) {
			l.finish()
			return
		}
		// Cleared before the renewal reads the generation: a Resume from before this
		// point is already in what the renewal sends.
		l.mu.Lock()
		l.resumed = false
		l.mu.Unlock()
		if l.renewOnce() {
			continue
		}
		if l.ctx.Err() != nil {
			l.finish()
			return
		}
		if l.finishLost(lost) {
			return
		}
	}
}

// finish marks the goroutine inactive.
func (l *Lease) finish() {
	l.mu.Lock()
	l.active = false
	l.mu.Unlock()
}

// finishLost marks the goroutine inactive and signals the lost lease. It reports false,
// and does neither, when Resume was called while the refused renewal was on its way.
func (l *Lease) finishLost(lost chan struct{}) bool {
	l.mu.Lock()
	defer l.mu.Unlock()
	if l.resumed {
		return false
	}
	l.active = false
	close(lost)
	return true
}

// renewOnce sends one renewal and reports whether renewal should go on: true after a
// success or a transient failure (tried again next cycle), false when the lease is lost.
func (l *Lease) renewOnce() bool {
	c := l.r.client
	path := c.channelPath("/outbox/" + strconv.FormatUint(l.id, 10) + "/renew")
	var (
		payload     io.Reader
		contentType string
	)
	if l.generation != nil {
		if gen := l.generation(); gen > 0 {
			b, merr := contract.Renew{Generation: gen}.Marshal()
			if merr != nil {
				logf("channelkit: renew %d: %v", l.id, merr)
				return true
			}
			payload, contentType = bytes.NewReader(b), "application/json"
		}
	}
	body, status, err := c.doBounded(l.ctx, http.MethodPost, path, payload, contentType)
	if err != nil {
		return true
	}
	switch Classify(EndpointRenew, status, body) {
	case OK:
		if _, derr := contract.DecodeRenewResponse(body); derr != nil {
			logf("channelkit: renew %d: unreadable response: %v", l.id, derr)
		}
		return true
	case Retry:
		return true
	default: // StopRenewing, GiveUp, Fatal
		return false
	}
}
