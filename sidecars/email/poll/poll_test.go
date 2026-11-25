package poll

import (
	"errors"
	"fmt"
	"reflect"
	"testing"
	"time"

	imapv2 "github.com/emersion/go-imap/v2"

	"nucleosemail/config"
	"nucleosemail/daemon"
	"nucleosemail/extract"
	"nucleosemail/imap"
)

// fakeFetcher serves scripted messages and can die at a chosen uid, which is the only behaviour
// the watermark rule actually depends on.
type fakeFetcher struct {
	bodies  map[uint32][]byte
	dieAt   uint32
	fetched []uint32
}

func (f *fakeFetcher) Fetch(uid imapv2.UID) (imap.Raw, error) {
	f.fetched = append(f.fetched, uint32(uid))
	if f.dieAt != 0 && uint32(uid) == f.dieAt {
		return imap.Raw{}, errors.New("connection reset")
	}
	body, ok := f.bodies[uint32(uid)]
	if !ok {
		return imap.Raw{}, errors.New("no such message")
	}
	return imap.Raw{
		UID:          uint32(uid),
		InternalDate: time.Date(2026, 7, 28, 10, 0, 0, 0, time.UTC),
		Body:         body,
	}, nil
}

// bodyless answers ErrNoBody for the uids in `empty`, like a server that has no body section.
type bodyless struct {
	fakeFetcher
	empty map[uint32]bool
}

func (b *bodyless) Fetch(uid imapv2.UID) (imap.Raw, error) {
	if b.empty[uint32(uid)] {
		return imap.Raw{}, fmt.Errorf("uid %d %w", uid, imap.ErrNoBody)
	}
	return b.fakeFetcher.Fetch(uid)
}

func validMessage(subject string) []byte {
	return []byte("From: Ana <ana@company.com>\r\n" +
		"Subject: " + subject + "\r\n" +
		"Message-ID: <" + subject + "@company.com>\r\n" +
		"Content-Type: text/plain\r\n\r\n" +
		"body text\r\n")
}

func uidRange(from, to uint32) []imapv2.UID {
	var uids []imapv2.UID
	for uid := from; uid <= to; uid++ {
		uids = append(uids, imapv2.UID(uid))
	}
	return uids
}

func TestACycleContinuesAfterOneMailboxFails(t *testing.T) {
	failure := errors.New("mailbox unavailable")
	tests := []struct {
		name    string
		targets []Target
	}{
		{
			name: "inbox fails first",
			targets: []Target{
				{Mailbox: "INBOX", Direction: "inbound"},
				{Mailbox: "Sent Items", Direction: "outbound"},
			},
		},
		{
			name: "sent fails first",
			targets: []Target{
				{Mailbox: "Sent Items", Direction: "outbound"},
				{Mailbox: "INBOX", Direction: "inbound"},
			},
		},
	}

	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			var called []Target
			errs := Cycle(test.targets, func(target Target) error {
				called = append(called, target)
				if len(called) == 1 {
					return failure
				}
				return nil
			})

			if !reflect.DeepEqual(called, test.targets) {
				t.Fatalf("polled %v, want every target in order %v", called, test.targets)
			}
			if len(errs) != 1 || !errors.Is(errs[0], failure) {
				t.Fatalf("errors = %v, want exactly the first target's failure", errs)
			}
		})
	}
}

func TestTargetsOmitsSentWhenUnconfigured(t *testing.T) {
	withoutSent := Targets(config.Config{Mailbox: "INBOX"})
	wantWithoutSent := []Target{{Mailbox: "INBOX", Direction: "inbound"}}
	if !reflect.DeepEqual(withoutSent, wantWithoutSent) {
		t.Fatalf("Targets without sent mailbox = %v, want %v", withoutSent, wantWithoutSent)
	}

	withSent := Targets(config.Config{
		Mailbox:     "INBOX",
		SentMailbox: "[Gmail]/Sent Mail",
	})
	wantWithSent := []Target{
		{Mailbox: "INBOX", Direction: "inbound"},
		{Mailbox: "[Gmail]/Sent Mail", Direction: "outbound"},
	}
	if !reflect.DeepEqual(withSent, wantWithSent) {
		t.Fatalf("Targets with sent mailbox = %v, want %v", withSent, wantWithSent)
	}
}

// The reading that would lose mail: reporting the highest uid the SEARCH returned rather than the
// highest one actually read moves the núcleo's cursor over everything the dead connection never
// delivered.
func TestFetchDyingMidwayReportsWhatItRead(t *testing.T) {
	bodies := map[uint32][]byte{}
	for uid := uint32(1); uid <= 50; uid++ {
		bodies[uid] = validMessage("m")
	}
	fetcher := &fakeFetcher{bodies: bodies, dieAt: 12}

	messages, _, maxExamined := Collect(fetcher, uidRange(1, 50), MaxPerBatch, extract.Message)

	if maxExamined != 11 {
		t.Fatalf("max examined = %d, want 11 (the last uid actually read)", maxExamined)
	}
	if len(messages) != 11 {
		t.Fatalf("delivered %d messages, want 11", len(messages))
	}
}

// A message nobody can parse is a decision, not a failure: it is reported and the cursor passes it,
// or one corrupt message stalls the mailbox forever.
func TestACorruptMessageIsSkippedNotStalled(t *testing.T) {
	fetcher := &fakeFetcher{bodies: map[uint32][]byte{
		1: validMessage("first"),
		2: []byte("this is not a message at all"),
		3: validMessage("third"),
	}}

	messages, skipped, maxExamined := Collect(fetcher, uidRange(1, 3), MaxPerBatch, extract.Message)

	if len(messages) != 2 {
		t.Fatalf("delivered %d messages, want 2", len(messages))
	}
	if len(skipped) != 1 || skipped[0].UID != 2 {
		t.Fatalf("skipped = %+v, want exactly uid 2", skipped)
	}
	if maxExamined != 3 {
		t.Fatalf("max examined = %d, want 3 — a skip is still a decision", maxExamined)
	}
}

func TestABatchIsPagedNotDropped(t *testing.T) {
	bodies := map[uint32][]byte{}
	for uid := uint32(1); uid <= 250; uid++ {
		bodies[uid] = validMessage("m")
	}
	fetcher := &fakeFetcher{bodies: bodies}

	messages, _, maxExamined := Collect(fetcher, uidRange(1, 250), MaxPerBatch, extract.Message)

	if len(messages) != MaxPerBatch {
		t.Fatalf("delivered %d messages, want %d", len(messages), MaxPerBatch)
	}
	if maxExamined != MaxPerBatch {
		t.Fatalf("max examined = %d, want %d", maxExamined, MaxPerBatch)
	}
	if len(fetcher.fetched) != MaxPerBatch {
		t.Fatalf("fetched %d, want the page to stop at %d", len(fetcher.fetched), MaxPerBatch)
	}
}

// The first message failing means nothing was read all the way through, so nothing may move.
func TestAnImmediateFailureExaminesNothing(t *testing.T) {
	fetcher := &fakeFetcher{bodies: map[uint32][]byte{}, dieAt: 1}
	messages, skipped, maxExamined := Collect(
		fetcher,
		uidRange(1, 5),
		MaxPerBatch,
		extract.Message,
	)
	if len(messages) != 0 || len(skipped) != 0 || maxExamined != 0 {
		t.Fatalf("got %d messages, %d skipped, watermark %d — want nothing",
			len(messages), len(skipped), maxExamined)
	}
}

// A mailbox with nothing new answers `SearchAbove` with its own last message, because IMAP's `n:*`
// range always matches the highest uid present. Left in, it makes every idle poll claim there is
// one message to read.
func TestStrictlyAboveDropsTheCursorsOwnMessage(t *testing.T) {
	kept := StrictlyAbove([]imapv2.UID{8239}, 8239)
	if len(kept) != 0 {
		t.Fatalf("kept %v, want nothing above the cursor", kept)
	}
}

func TestStrictlyAboveKeepsGenuinelyNewMail(t *testing.T) {
	kept := StrictlyAbove([]imapv2.UID{8239, 8240, 8241}, 8239)
	if len(kept) != 2 || kept[0] != 8240 || kept[1] != 8241 {
		t.Fatalf("kept %v, want [8240 8241]", kept)
	}
}

// No cursor means no floor, and uid 0 is not a real uid — every message is new.
func TestStrictlyAboveKeepsEverythingWithoutACursor(t *testing.T) {
	kept := StrictlyAbove([]imapv2.UID{1, 2, 3}, 0)
	if len(kept) != 3 {
		t.Fatalf("kept %v, want all three", kept)
	}
}

func TestTheSentFolderIsReadForItsRecipients(t *testing.T) {
	raw := []byte("From: Ana <ana@example.test>\r\n" +
		"To: Maria <maria@example.test>, oncall@example.test\r\n" +
		"Subject: hello\r\n" +
		"Message-ID: <hello@example.test>\r\n" +
		"Content-Type: text/plain\r\n\r\n" +
		"body text\r\n")
	fetcher := &fakeFetcher{bodies: map[uint32][]byte{1: raw}}

	outbound, _, _ := Collect(fetcher, uidRange(1, 1), MaxPerBatch, ExtractorFor("outbound"))
	inbound, _, _ := Collect(fetcher, uidRange(1, 1), MaxPerBatch, ExtractorFor("inbound"))

	if len(outbound) != 1 || len(inbound) != 1 {
		t.Fatalf("got %d outbound and %d inbound messages, want one of each",
			len(outbound), len(inbound))
	}
	if outbound[0].Headers["to"] == "" {
		t.Fatalf("outbound headers = %+v, want recipients", outbound[0].Headers)
	}
	if _, ok := inbound[0].Headers["to"]; ok {
		t.Fatalf("inbound headers = %+v, must not forward recipients", inbound[0].Headers)
	}
}

// A message with no body at the head of the batch is a decision, not a failure: recorded as a
// skip, the cursor passes it, or the same uid stalls the mailbox on every poll.
func TestABodylessMessageIsSkippedNotStalled(t *testing.T) {
	fetcher := &bodyless{
		fakeFetcher: fakeFetcher{bodies: map[uint32][]byte{2: validMessage("second")}},
		empty:       map[uint32]bool{1: true},
	}

	messages, skipped, maxExamined := Collect(fetcher, uidRange(1, 2), MaxPerBatch, extract.Message)

	if len(messages) != 1 {
		t.Fatalf("delivered %d messages, want 1", len(messages))
	}
	if len(skipped) != 1 || skipped[0].UID != 1 {
		t.Fatalf("skipped = %+v, want exactly uid 1", skipped)
	}
	if maxExamined != 2 {
		t.Fatalf("max examined = %d, want 2", maxExamined)
	}

	// Even when the bodyless one is the only message, the cursor must move past it.
	_, _, only := Collect(&bodyless{empty: map[uint32]bool{1: true}}, uidRange(1, 1), MaxPerBatch, extract.Message)
	if only != 1 {
		t.Fatalf("max examined = %d, want 1", only)
	}
}

// fakeSession is one IMAP connection serving several mailboxes. A mailbox missing from `folders`
// fails to select, like a sent folder that does not exist on the server.
type fakeSession struct {
	folders  map[string]map[uint32][]byte
	selected string
	selects  []string
}

func (s *fakeSession) Select(mailbox string) (uint32, error) {
	s.selects = append(s.selects, mailbox)
	if _, ok := s.folders[mailbox]; !ok {
		s.selected = ""
		return 0, fmt.Errorf("could not select %s: NO [NONEXISTENT]", mailbox)
	}
	s.selected = mailbox
	return 1, nil
}

func (s *fakeSession) uids() []imapv2.UID {
	var out []imapv2.UID
	for uid := uint32(1); uid <= uint32(len(s.folders[s.selected])); uid++ {
		out = append(out, imapv2.UID(uid))
	}
	return out
}

func (s *fakeSession) SearchAbove(uint32) ([]imapv2.UID, error)    { return s.uids(), nil }
func (s *fakeSession) SearchSince(time.Time) ([]imapv2.UID, error) { return s.uids(), nil }

func (s *fakeSession) Fetch(uid imapv2.UID) (imap.Raw, error) {
	return (&fakeFetcher{bodies: s.folders[s.selected]}).Fetch(uid)
}

type recordingDaemon struct{ batches []daemon.Batch }

func (d *recordingDaemon) GetCursor(string) (*daemon.Cursor, error) { return nil, nil }

func (d *recordingDaemon) Deliver(batch daemon.Batch) (daemon.IngestResult, error) {
	d.batches = append(d.batches, batch)
	return daemon.IngestResult{Ingested: len(batch.Messages), Cursor: batch.MaxUIDExamined}, nil
}

func sentMessage() []byte {
	return []byte("From: Ana <ana@example.test>\r\n" +
		"To: Maria <maria@example.test>\r\n" +
		"Subject: private plans\r\n" +
		"Message-ID: <sent1@example.test>\r\n" +
		"Content-Type: text/plain\r\n\r\n" +
		"SECRET-BODY-TEXT\r\n")
}

func TestAPassUsesOneConnectionForBothMailboxesAndKeepsTheSentBodyOut(t *testing.T) {
	session := &fakeSession{folders: map[string]map[uint32][]byte{
		"INBOX":     {1: validMessage("in")},
		"Sent Mail": {1: sentMessage()},
	}}
	sink := &recordingDaemon{}
	targets := Targets(config.Config{Mailbox: "INBOX", SentMailbox: "Sent Mail"})

	if errs := Pass(session, sink, targets); len(errs) != 0 {
		t.Fatalf("errors = %v, want none", errs)
	}
	if !reflect.DeepEqual(session.selects, []string{"INBOX", "Sent Mail"}) {
		t.Fatalf("selects = %v, want both mailboxes on the one session", session.selects)
	}
	if len(sink.batches) != 2 {
		t.Fatalf("delivered %d batches, want 2", len(sink.batches))
	}
	inbox, sent := sink.batches[0], sink.batches[1]
	if inbox.Direction != "inbound" || sent.Direction != "outbound" {
		t.Fatalf("directions = %q/%q, want inbound/outbound", inbox.Direction, sent.Direction)
	}
	if len(sent.Messages) != 1 {
		t.Fatalf("sent messages = %d, want 1", len(sent.Messages))
	}
	m := sent.Messages[0]
	if m.BodyText != "" || m.HasAttachments || len(m.Attachments) != 0 {
		t.Fatalf("sent message carries content: %+v", m)
	}
	if m.Headers["to"] == "" || m.Subject != "private plans" || m.MessageID == "" || m.FromAddr == "" || m.ReceivedAt == "" {
		t.Fatalf("sent message lost its metadata: %+v", m)
	}
}

// Degradation (§11): a sent folder that does not exist is reported and the INBOX is still
// delivered, in either order.
func TestAMissingSentFolderDoesNotStopTheInbox(t *testing.T) {
	for _, order := range [][]Target{
		{{Mailbox: "INBOX", Direction: "inbound"}, {Mailbox: "Nope", Direction: "outbound"}},
		{{Mailbox: "Nope", Direction: "outbound"}, {Mailbox: "INBOX", Direction: "inbound"}},
	} {
		session := &fakeSession{folders: map[string]map[uint32][]byte{
			"INBOX": {1: validMessage("in")},
		}}
		sink := &recordingDaemon{}

		errs := Pass(session, sink, order)

		if len(errs) != 1 {
			t.Fatalf("errors = %v, want exactly the sent folder's", errs)
		}
		if len(sink.batches) != 1 || sink.batches[0].Mailbox != "INBOX" || len(sink.batches[0].Messages) != 1 {
			t.Fatalf("batches = %+v, want the INBOX delivered alone", sink.batches)
		}
	}
}

func TestWithoutASentMailboxOnlyTheInboxIsPolled(t *testing.T) {
	session := &fakeSession{folders: map[string]map[uint32][]byte{"INBOX": {1: validMessage("in")}}}
	sink := &recordingDaemon{}

	errs := Pass(session, sink, Targets(config.Config{Mailbox: "INBOX"}))

	if len(errs) != 0 || !reflect.DeepEqual(session.selects, []string{"INBOX"}) {
		t.Fatalf("errs=%v selects=%v, want the inbox only", errs, session.selects)
	}
	for _, b := range sink.batches {
		if b.Direction != "inbound" {
			t.Fatalf("batch direction %q, want inbound only", b.Direction)
		}
	}
}

// cursorDaemon keys cursors by mailbox and can refuse delivery for one of them.
type cursorDaemon struct {
	recordingDaemon
	asked   []string
	failFor string
}

func (d *cursorDaemon) GetCursor(mailbox string) (*daemon.Cursor, error) {
	d.asked = append(d.asked, mailbox)
	return nil, nil
}

func (d *cursorDaemon) Deliver(batch daemon.Batch) (daemon.IngestResult, error) {
	if batch.Mailbox == d.failFor {
		return daemon.IngestResult{}, errors.New("daemon refused the batch")
	}
	return d.recordingDaemon.Deliver(batch)
}

// §11: a failed delivery for one mailbox is reported and leaves the other delivered, and each
// mailbox asks the núcleo for its own cursor.
func TestADeliveryFailureInOneMailboxDoesNotAffectTheOther(t *testing.T) {
	for _, failing := range []string{"INBOX", "Sent Mail"} {
		session := &fakeSession{folders: map[string]map[uint32][]byte{
			"INBOX":     {1: validMessage("in")},
			"Sent Mail": {1: sentMessage()},
		}}
		sink := &cursorDaemon{failFor: failing}
		targets := Targets(config.Config{Mailbox: "INBOX", SentMailbox: "Sent Mail"})

		errs := Pass(session, sink, targets)

		if len(errs) != 1 {
			t.Fatalf("failing %s: errors = %v, want exactly one", failing, errs)
		}
		if len(sink.batches) != 1 || sink.batches[0].Mailbox == failing {
			t.Fatalf("failing %s: batches = %+v, want only the other mailbox", failing, sink.batches)
		}
		if !reflect.DeepEqual(sink.asked, []string{"INBOX", "Sent Mail"}) {
			t.Fatalf("cursors asked for %v, want one per mailbox", sink.asked)
		}
	}
}
