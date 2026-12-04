// §spec agente-nas-abas-do-dono

package serve

import (
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"sync"
	"testing"
	"time"

	"nucleosbrowser/browser"
)

func ownerServer(t *testing.T, driver browser.Driver) *httptest.Server {
	t.Helper()
	mux := http.NewServeMux()
	ownerRoutes(mux, token, driver)
	server := httptest.NewServer(mux)
	t.Cleanup(server.Close)
	return server
}

var ownerPaths = []string{"/owner/attach", "/owner/detach", "/owner/navigations", "/owner/navigation/answer", "/owner/sites"}

func TestOwnerRoutesNeedTheToken(t *testing.T) {
	server := ownerServer(t, &browser.Fake{})
	for _, path := range ownerPaths {
		if got := post(t, server, path, map[string]string{"session_id": "s1"}, false).StatusCode; got != http.StatusUnauthorized {
			t.Errorf("%s without a token: got %d, want 401", path, got)
		}
	}
}

func TestOwnerRoutesAnswer501WithoutAnOwnerCapableDriver(t *testing.T) {
	// Embedding the interface hides the OwnerTabs methods of the Fake.
	server := ownerServer(t, struct{ browser.Driver }{&browser.Fake{}})
	for _, path := range ownerPaths {
		body := map[string]string{"cdp_http": "http://127.0.0.1:9222", "target_id": "T1", "session_id": "s1", "id": "n1"}
		if got := post(t, server, path, body, true).StatusCode; got != http.StatusNotImplemented {
			t.Errorf("%s: got %d, want 501", path, got)
		}
	}
}

func TestOwnerRoutesRejectMissingFields(t *testing.T) {
	fake := &browser.Fake{}
	server := ownerServer(t, fake)
	cases := []struct {
		path string
		body map[string]string
	}{
		{"/owner/attach", map[string]string{"cdp_http": "http://127.0.0.1:9222"}},
		{"/owner/attach", map[string]string{"target_id": "T1"}},
		{"/owner/detach", map[string]string{}},
		{"/owner/navigations", map[string]string{}},
		{"/owner/navigation/answer", map[string]string{"session_id": "s1"}},
		{"/owner/navigation/answer", map[string]string{"id": "n1"}},
		{"/owner/sites", map[string]string{}},
	}
	for _, c := range cases {
		if got := post(t, server, c.path, c.body, true).StatusCode; got != http.StatusBadRequest {
			t.Errorf("%s %v: got %d, want 400", c.path, c.body, got)
		}
	}
	if len(fake.OwnerAttached)+len(fake.OwnerDetached)+len(fake.OwnerPolled)+len(fake.OwnerAnswered)+len(fake.OwnerSites) != 0 {
		t.Error("a rejected request reached the driver")
	}
}

func TestOwnerAttachReplyCarriesTheSessionAndSite(t *testing.T) {
	fake := &browser.Fake{OwnerSite: "example.org"}
	server := ownerServer(t, fake)
	response := post(t, server, "/owner/attach", browser.OwnerAttachRequest{CDPHTTP: "http://127.0.0.1:9222", TargetID: "T1"}, true)
	if response.StatusCode != http.StatusOK {
		t.Fatalf("status = %d", response.StatusCode)
	}
	var reply browser.OwnerAttachReply
	if err := json.NewDecoder(response.Body).Decode(&reply); err != nil {
		t.Fatalf("decode: %v", err)
	}
	if reply.Site != "example.org" || reply.Session.ID == "" {
		t.Fatalf("reply = %+v", reply)
	}
	if len(fake.OwnerAttached) != 1 || fake.OwnerAttached[0].TargetID != "T1" {
		t.Fatalf("attached = %+v", fake.OwnerAttached)
	}
}

func TestOwnerErrorsMapToStatuses(t *testing.T) {
	cases := []struct {
		err  error
		want int
	}{
		{browser.ErrTabBusy, http.StatusConflict},
		{browser.ErrNoSuchNavigation, http.StatusNotFound},
		{browser.ErrNotOwnerSession, http.StatusNotFound},
		{browser.ErrNoSuchTarget, http.StatusNotFound},
		{browser.ErrNoSuchSession, http.StatusNotFound},
	}
	for _, c := range cases {
		server := ownerServer(t, &browser.Fake{OwnerErr: c.err})
		got := post(t, server, "/owner/attach", browser.OwnerAttachRequest{CDPHTTP: "http://127.0.0.1:9222", TargetID: "T1"}, true)
		if got.StatusCode != c.want {
			t.Errorf("attach with %v: got %d, want %d", c.err, got.StatusCode, c.want)
		}
		got = post(t, server, "/owner/navigation/answer", browser.OwnerAnswerRequest{SessionID: "s1", ID: "n1"}, true)
		if got.StatusCode != c.want {
			t.Errorf("answer with %v: got %d, want %d", c.err, got.StatusCode, c.want)
		}
	}
}

func TestOwnerTabBusyBodyIsTheStableCode(t *testing.T) {
	server := ownerServer(t, &browser.Fake{OwnerErr: browser.ErrTabBusy})
	response := post(t, server, "/owner/attach", browser.OwnerAttachRequest{CDPHTTP: "http://127.0.0.1:9222", TargetID: "T1"}, true)
	var body map[string]string
	if err := json.NewDecoder(response.Body).Decode(&body); err != nil || body["error"] != "tab_busy" {
		t.Fatalf("body = %v, %v", body, err)
	}
}

func TestOwnerUnexpectedErrorIsNotA2xx(t *testing.T) {
	server := ownerServer(t, &browser.Fake{OwnerErr: errors.New("boom")})
	response := post(t, server, "/owner/sites", browser.OwnerSitesRequest{SessionID: "s1", Sites: []string{"a.test"}}, true)
	if response.StatusCode < 400 {
		t.Fatalf("status = %d", response.StatusCode)
	}
}

func TestOwnerNavigationsAnswersAnEmptyArrayNotNull(t *testing.T) {
	fake := &browser.Fake{OwnerSite: "example.org"}
	server := ownerServer(t, fake)
	var reply browser.OwnerAttachReply
	attach := post(t, server, "/owner/attach", browser.OwnerAttachRequest{CDPHTTP: "http://127.0.0.1:9222", TargetID: "T1"}, true)
	if err := json.NewDecoder(attach.Body).Decode(&reply); err != nil {
		t.Fatalf("decode: %v", err)
	}

	response := post(t, server, "/owner/navigations", browser.OwnerNavigationsRequest{SessionID: reply.Session.ID, WaitMS: 1500}, true)
	var raw json.RawMessage
	if err := json.NewDecoder(response.Body).Decode(&raw); err != nil || string(raw) != "[]" {
		t.Fatalf("empty poll = %s, %v", raw, err)
	}
	if len(fake.OwnerPolled) != 1 || fake.OwnerPolled[0] != 1500*time.Millisecond {
		t.Fatalf("wait = %v", fake.OwnerPolled)
	}

	fake.OwnerSuspended = []browser.SuspendedNavigation{{ID: "n1", SessionID: reply.Session.ID, URL: "https://bank.test/", Site: "bank.test"}}
	response = post(t, server, "/owner/navigations", browser.OwnerNavigationsRequest{SessionID: reply.Session.ID}, true)
	var out []browser.SuspendedNavigation
	if err := json.NewDecoder(response.Body).Decode(&out); err != nil || len(out) != 1 || out[0].Site != "bank.test" {
		t.Fatalf("poll = %+v, %v", out, err)
	}
}

func TestOwnerDetachAnswerAndSitesAre204(t *testing.T) {
	fake := &browser.Fake{}
	server := ownerServer(t, fake)
	var reply browser.OwnerAttachReply
	attach := post(t, server, "/owner/attach", browser.OwnerAttachRequest{CDPHTTP: "http://127.0.0.1:9222", TargetID: "T1"}, true)
	if err := json.NewDecoder(attach.Body).Decode(&reply); err != nil {
		t.Fatalf("decode: %v", err)
	}
	id := reply.Session.ID

	if got := post(t, server, "/owner/navigation/answer", browser.OwnerAnswerRequest{SessionID: id, ID: "n1", Allow: true}, true).StatusCode; got != http.StatusNoContent {
		t.Errorf("answer: got %d", got)
	}
	if got := post(t, server, "/owner/sites", browser.OwnerSitesRequest{SessionID: id, Sites: []string{"bank.test"}}, true).StatusCode; got != http.StatusNoContent {
		t.Errorf("sites: got %d", got)
	}
	if got := post(t, server, "/owner/detach", browser.EmbeddedSessionRequest{SessionID: id}, true).StatusCode; got != http.StatusNoContent {
		t.Errorf("detach: got %d", got)
	}
	if len(fake.OwnerAnswered) != 1 || !fake.OwnerAnswered[0].Allow || fake.OwnerAnswered[0].ID != "n1" {
		t.Errorf("answered = %+v", fake.OwnerAnswered)
	}
	if len(fake.OwnerSites) != 1 || fake.OwnerSites[0].Sites[0] != "bank.test" {
		t.Errorf("sites = %+v", fake.OwnerSites)
	}
	if len(fake.OwnerDetached) != 1 || fake.OwnerDetached[0] != id {
		t.Errorf("detached = %v", fake.OwnerDetached)
	}
}

func TestOwnerHumanIs204AndUnknownSessionIs404(t *testing.T) {
	fake := &browser.Fake{}
	server := ownerServer(t, fake)
	var reply browser.OwnerAttachReply
	attach := post(t, server, "/owner/attach", browser.OwnerAttachRequest{CDPHTTP: "http://127.0.0.1:9222", TargetID: "T1"}, true)
	if err := json.NewDecoder(attach.Body).Decode(&reply); err != nil {
		t.Fatalf("decode: %v", err)
	}
	if got := post(t, server, "/owner/human", browser.EmbeddedSessionRequest{SessionID: reply.Session.ID}, true).StatusCode; got != http.StatusNoContent {
		t.Errorf("human: got %d", got)
	}
	if got := post(t, server, "/owner/human", browser.EmbeddedSessionRequest{SessionID: "nope"}, true).StatusCode; got != http.StatusNotFound {
		t.Errorf("unknown: got %d", got)
	}
	if len(fake.OwnerHuman) != 2 {
		t.Errorf("human = %v", fake.OwnerHuman)
	}
}

// TestOwnerRoutesAreSafeUnderConcurrentRequests guards the per-request decode: a request value shared
// between calls would be a data race (run with -race).
func TestOwnerRoutesAreSafeUnderConcurrentRequests(t *testing.T) {
	fake := &browser.Fake{}
	server := ownerServer(t, fake)
	var wg sync.WaitGroup
	for i := range 16 {
		wg.Add(1)
		go func() {
			defer wg.Done()
			id := browser.SessionID(fmt.Sprintf("s%d", i))
			post(t, server, "/owner/attach", browser.OwnerAttachRequest{CDPHTTP: "http://127.0.0.1:9222", TargetID: fmt.Sprintf("T%d", i)}, true)
			post(t, server, "/owner/navigations", browser.OwnerNavigationsRequest{SessionID: id}, true)
			post(t, server, "/owner/sites", browser.OwnerSitesRequest{SessionID: id, Sites: []string{"a.test"}}, true)
		}()
	}
	wg.Wait()
	if len(fake.OwnerAttached) != 16 {
		t.Fatalf("attached = %d, want 16", len(fake.OwnerAttached))
	}
}
