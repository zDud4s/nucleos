package kit

import (
	"context"
	"errors"
	"runtime/debug"
	"time"

	"nucleoschannelkit/clock"
	"nucleoschannelkit/contract"
)

// DefaultShutdownGrace is how long Run keeps waiting for in-flight executions, and
// how long their final acks may keep retrying, once its context is cancelled.
const DefaultShutdownGrace = 10 * time.Second

// ReasonAdapterPanic is the failure reason of an ack sent for an Execute that panicked.
const ReasonAdapterPanic = "adapter_panic"

// shutdownGrace returns the configured grace period or the default.
func (r *Runner) shutdownGrace() time.Duration {
	if r.ShutdownGrace > 0 {
		return r.ShutdownGrace
	}
	return DefaultShutdownGrace
}

// runAction executes one leased action and acknowledges the outcome.
//
// ctx is the Run context: it is the one Execute sees, and it is cancelled on
// shutdown. hard outlives it by the shutdown grace (Run cancels it when the grace
// elapses): the lease renewal and the ack, with its retries, run on hard, so an
// action that finishes while the kit is stopping is still settled. A cancelled
// Execute sends no ack at all: the lease expires and the core redelivers.
// The caller releases the Inflight entry when runAction returns, i.e. after the
// ack settled, whatever the outcome (panic included).
//
// Every ack, and since contract 1.2 every lease renewal, echoes the lease generation
// of the delivery it settles: the action's own, or a newer one recorded by a
// redelivery skipped meanwhile.
func (r *Runner) runAction(ctx, hard context.Context, client *Client, caps contract.Capabilities, a contract.Action) {
	id := a.ActionID()
	gen := a.LeaseGeneration()
	r.noteGeneration(id, gen)
	if r.Guard != nil {
		if ack := r.Guard(caps, a); ack != nil {
			veto := *ack
			veto.Generation = r.generationOf(id, gen)
			r.ackLogged(hard, client, id, veto)
			return
		}
	}
	lease := NewRenewer(client).StartWithGeneration(hard, id, func() uint64 { return r.generationOf(id, gen) })
	r.trackLease(id, lease)
	defer r.untrackLease(id)
	defer lease.Stop()

	r.Stats.Executions.Add(1)
	refs, err := r.execute(ctx, a)
	ack, send := AckFromResult(refs, err)
	if !send {
		return
	}
	ack.Generation = r.generationOf(id, gen)
	r.ackLogged(hard, client, id, ack)
}

// execute calls the adapter and turns a panic into a retryable adapter_panic failure.
func (r *Runner) execute(ctx context.Context, a contract.Action) (refs []string, err error) {
	defer func() {
		if p := recover(); p != nil {
			r.Stats.Panics.Add(1)
			logf("channelkit: adapter panic executing action %d: %v\n%s", a.ActionID(), p, debug.Stack())
			refs = nil
			err = Retryable(ReasonAdapterPanic, 0)
		}
	}()
	return dispatch(ctx, r.Adapter, a)
}

// dispatch hands a to the adapter: create_topic goes to its TopicCreator (the new
// thread id is the only platform ref), rename_topic to its TopicRenamer (no refs),
// everything else to Execute.
func dispatch(ctx context.Context, ad Adapter, a contract.Action) ([]string, error) {
	if rt, ok := a.(contract.RenameTopic); ok {
		renamer, ok := ad.(TopicRenamer)
		if !ok {
			return nil, Permanent(ReasonUnsupportedCapability)
		}
		return nil, renamer.RenameTopic(ctx, rt.Conversation, rt.ThreadID, rt.Name)
	}
	ct, ok := a.(contract.CreateTopic)
	if !ok {
		return ad.Execute(ctx, a)
	}
	creator, ok := ad.(TopicCreator)
	if !ok {
		return nil, Permanent(ReasonUnsupportedCapability)
	}
	threadID, err := creator.CreateTopic(ctx, ct.Conversation, ct.Name)
	if err != nil {
		return nil, err
	}
	return []string{threadID}, nil
}

// ackLogged sends an ack with retry and logs a failure to settle it.
func (r *Runner) ackLogged(ctx context.Context, client *Client, id uint64, ack contract.Ack) {
	_, err := client.AckWithRetry(ctx, id, ack)
	switch {
	case err == nil:
	case errors.Is(err, ErrFatal):
		// 401/403/409 on an ack: no retry can fix it, the process must terminate.
		logf("channelkit: ack %d: %v", id, err)
		r.failFatal(err)
	case ctx.Err() == nil:
		logf("channelkit: ack %d: %v", id, err)
	}
}

// drain waits until done is closed. Once ctx is cancelled it waits at most the
// shutdown grace, measured on clk; the caller then cancels the hard context, which
// aborts every pending ack and renewal, and Run returns.
func (r *Runner) drain(ctx context.Context, clk clock.Clock, done <-chan struct{}) {
	select {
	case <-done:
		return
	case <-ctx.Done():
	}
	timer := clk.NewTimer(r.shutdownGrace())
	defer timer.Stop()
	select {
	case <-done:
	case <-timer.C():
		logf("channelkit: shutdown grace %s elapsed with executions still in flight", r.shutdownGrace())
	}
}
