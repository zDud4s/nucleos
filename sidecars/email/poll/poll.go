// Package poll is the sidecar's one loop: read what is new, deliver it, let the núcleo move the
// cursor.
package poll

import (
	"errors"
	"fmt"
	"log"
	"time"

	imapv2 "github.com/emersion/go-imap/v2"

	"nucleosemail/config"
	"nucleosemail/daemon"
	"nucleosemail/extract"
	"nucleosemail/imap"
)

// MaxPerBatch matches the núcleo's ceiling. Paging is this side's job: a batch past it is rejected
// with a 400 rather than silently truncated, which is the behaviour that makes the limit real.
const MaxPerBatch = 200

// ResyncWindow is how far back a mailbox is read when the stored position means nothing — no
// cursor at all, or a UIDVALIDITY change that rebuilt the server's uid space. The núcleo's own
// backfill cutoff decides what is worth triaging out of that; this bound only stops a first sync
// from walking a decade of archive.
const ResyncWindow = 7 * 24 * time.Hour

// Fetcher is the one thing the collector needs from a mailbox, so the rule that decides how far the
// cursor may move can be tested without a server.
type Fetcher interface {
	Fetch(uid imapv2.UID) (imap.Raw, error)
}

// Extractor turns raw bytes into a delivery record. The inbox and the sent folder use different
// ones because they are interested in different parties.
type Extractor func(raw []byte, uid uint32, internalDate time.Time) (daemon.Message, error)

// ExtractorFor picks the reader for a target's direction.
func ExtractorFor(direction string) Extractor {
	if direction == "outbound" {
		return extract.SentMessage
	}
	// The inbox reader is the safe default: unknown directions must not expose unchosen recipients.
	return extract.Message
}

type Target struct {
	Mailbox   string
	Direction string
}

func Targets(cfg config.Config) []Target {
	targets := []Target{{
		Mailbox:   cfg.Mailbox,
		Direction: "inbound",
	}}
	if cfg.SentMailbox != "" {
		targets = append(targets, Target{
			Mailbox:   cfg.SentMailbox,
			Direction: "outbound",
		})
	}
	return targets
}

func Cycle(targets []Target, poll func(Target) error) []error {
	var failures []error
	for _, target := range targets {
		if err := poll(target); err != nil {
			failures = append(failures, err)
		}
	}
	return failures
}

// Collect reads messages in uid order and reports how far it actually got.
//
// `maxExamined` is the highest uid whose fetch COMPLETED and produced a decision — a delivered
// message or a recorded skip. It is deliberately NOT the highest uid the search returned: a
// connection that dies at the twelfth of fifty must report the twelfth, or the núcleo advances its
// cursor over thirty-eight messages nobody ever read, and they are gone with no way to notice.
//
// A message that cannot be parsed is a DECISION, not a failure: it is recorded as skipped, the
// watermark passes it, and the user is told. Otherwise one corrupt message stalls the mailbox
// forever.
func Collect(fetcher Fetcher, uids []imapv2.UID, limit int, extractor Extractor) (
	messages []daemon.Message,
	skipped []daemon.Skipped,
	maxExamined uint32,
) {
	for index, uid := range uids {
		if index >= limit {
			break
		}
		raw, err := fetcher.Fetch(uid)
		if errors.Is(err, imap.ErrNoMessage) || errors.Is(err, imap.ErrNoBody) {
			// The server has nothing readable at this uid. Retrying it forever would stall the
			// cursor behind it, so it is recorded as a skip like any unparseable message.
			skipped = append(skipped, daemon.Skipped{UID: uint32(uid), Reason: err.Error()})
			if uint32(uid) > maxExamined {
				maxExamined = uint32(uid)
			}
			continue
		}
		if err != nil {
			// The connection, not the message. Stop here and report only what was read.
			log.Printf("email: fetch of uid %d failed (%v) — stopping this pass", uid, err)
			break
		}

		message, err := extractor(raw.Body, raw.UID, raw.InternalDate)
		if err != nil {
			skipped = append(skipped, daemon.Skipped{
				UID:    raw.UID,
				Reason: err.Error(),
			})
		} else {
			messages = append(messages, message)
		}
		if raw.UID > maxExamined {
			maxExamined = raw.UID
		}
	}
	return messages, skipped, maxExamined
}

// lastSeen reports the stored position for logging, with 0 standing for "no cursor yet".
func lastSeen(cursor *daemon.Cursor) uint32 {
	if cursor == nil {
		return 0
	}
	return cursor.LastUID
}

// StrictlyAbove drops uids the cursor has already passed.
//
// IMAP's `n:*` range always matches the highest message in the mailbox, even when nothing sits
// above `n` — so a caught-up mailbox answers a search for "anything after 8239" with message 8239
// itself. The núcleo's dedup already absorbed that, but silently: every poll reported one message
// to read and zero delivered, which made "nothing new" unreachable in the log and turned the line
// that distinguishes a healthy poll from a broken one into noise.
func StrictlyAbove(uids []imapv2.UID, lastUID uint32) []imapv2.UID {
	kept := make([]imapv2.UID, 0, len(uids))
	for _, uid := range uids {
		if uint32(uid) > lastUID {
			kept = append(kept, uid)
		}
	}
	return kept
}

// Session is the IMAP connection as the poll loop uses it: one login, many mailboxes selected in
// turn. It is an interface so the one-connection rule and the per-mailbox isolation can be tested
// without a server.
type Session interface {
	Fetcher
	Select(mailbox string) (uint32, error)
	SearchAbove(lastUID uint32) ([]imapv2.UID, error)
	SearchSince(since time.Time) ([]imapv2.UID, error)
}

// Deliverer is the slice of the núcleo's client that Once needs.
type Deliverer interface {
	GetCursor(mailbox string) (*daemon.Cursor, error)
	Deliver(batch daemon.Batch) (daemon.IngestResult, error)
}

// Once performs a single poll of one target over an already-open session.
func Once(conn Session, client Deliverer, target Target) error {
	cursor, err := client.GetCursor(target.Mailbox)
	if err != nil {
		return err
	}

	uidValidity, err := conn.Select(target.Mailbox)
	if err != nil {
		return err
	}

	var uids []imapv2.UID
	if cursor == nil || cursor.UIDValidity != uidValidity {
		// The stored position is not a position any more, so fall back to a time window.
		uids, err = conn.SearchSince(time.Now().Add(-ResyncWindow))
	} else {
		uids, err = conn.SearchAbove(cursor.LastUID)
		if err == nil {
			uids = StrictlyAbove(uids, cursor.LastUID)
		}
	}
	if err != nil {
		return err
	}
	if len(uids) == 0 {
		// Said out loud, every time. A poll that finds nothing used to be silent, which made
		// silence mean both "connected, nothing new" and "never connected at all" — and those are
		// the two things a person setting this up most needs to tell apart.
		log.Printf("email: %s has nothing new above uid %d", target.Mailbox, lastSeen(cursor))
		return nil
	}
	log.Printf("email: %s has %d message(s) to read", target.Mailbox, len(uids))

	messages, skipped, maxExamined := Collect(
		conn,
		uids,
		MaxPerBatch,
		ExtractorFor(target.Direction),
	)
	if maxExamined == 0 {
		// Nothing was read all the way through; delivering would move the cursor over mail nobody
		// examined.
		return nil
	}

	result, err := client.Deliver(daemon.Batch{
		Mailbox:        target.Mailbox,
		Direction:      target.Direction,
		UIDValidity:    uidValidity,
		MaxUIDExamined: maxExamined,
		Skipped:        skipped,
		Messages:       messages,
	})
	if err != nil {
		// The cursor lives in the núcleo, so a failed delivery simply repeats next pass. There is
		// no local state to roll back — which is the point of keeping the cursor there.
		return err
	}

	log.Printf(
		"email: %s delivered %d message(s), %d duplicate(s), %d skipped; cursor now %d",
		target.Mailbox, result.Ingested, result.Duplicates, len(skipped), result.Cursor,
	)
	return nil
}

// Pass polls every target over ONE connection and isolates failures per target: a sent folder that
// does not exist is reported and the inbox is unaffected, in either order. Cursors live per mailbox
// in the núcleo, so a failure leaves no state that could contaminate the other target.
func Pass(conn Session, client Deliverer, targets []Target) []error {
	return Cycle(targets, func(target Target) error {
		if err := Once(conn, client, target); err != nil {
			return fmt.Errorf("%s mailbox %q: %w", target.Direction, target.Mailbox, err)
		}
		return nil
	})
}

// Run polls until the process is stopped. Errors are logged and retried on the next tick: the
// daemon supervises this process, and a mailbox that is briefly unreachable is not an emergency.
// One IMAP connection per cycle serves every mailbox.
func Run(cfg config.Config, client *daemon.Client) {
	targets := Targets(cfg)
	for {
		conn, err := imap.Dial(cfg.Addr(), cfg.Username, cfg.Password)
		if err != nil {
			log.Printf("email: poll failed: %v", err)
		} else {
			for _, err := range Pass(conn, client, targets) {
				log.Printf("email: poll failed: %v", err)
			}
			conn.Close()
		}
		time.Sleep(cfg.PollInterval)
	}
}
