// §spec browser-accoes-fiaveis
package serve

import (
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"strings"
	"testing"

	"nucleosbrowser/browser"
	"nucleosbrowser/cdp"
)

// TestDriverErrorsSayWhatToDoNext. A 502 names what kind of failure it was and what to do about it,
// and nothing of the error's own text.
func TestDriverErrorsSayWhatToDoNext(t *testing.T) {
	const secret = "secret.example"
	load := func(errorText string) error {
		return fmt.Errorf("navigating to https://%s/: %w", secret, browser.LoadFailed(errorText))
	}
	body := func(t *testing.T, response *http.Response) string {
		t.Helper()
		if response.StatusCode != http.StatusBadGateway {
			t.Fatalf("status = %d, want 502", response.StatusCode)
		}
		read, err := io.ReadAll(response.Body)
		if err != nil {
			t.Fatalf("read body: %v", err)
		}
		if strings.Contains(string(read), secret) {
			t.Errorf("the body carries the error's own text: %q", read)
		}
		return string(read)
	}

	opens := []struct {
		name string
		err  error
		want []string
	}{
		{"dns", load("net::ERR_NAME_NOT_RESOLVED"), []string{"(dns)", "net::ERR_NAME_NOT_RESOLVED", "confirm the URL"}},
		{"tls", load("net::ERR_CERT_AUTHORITY_INVALID"), []string{"(tls)", "net::ERR_CERT_AUTHORITY_INVALID", "confirm the URL"}},
		{"gone", fmt.Errorf("%s: %w", secret, cdp.ErrClosed), []string{"(browser-gone)", "open a new one"}},
	}
	for _, c := range opens {
		t.Run(c.name, func(t *testing.T) {
			server := testServer(t, &browser.Fake{FenceAttached: true, OpenErr: c.err})
			got := body(t, post(t, server, "/open", opening("https://example.org/"), true))
			for _, want := range c.want {
				if !strings.Contains(got, want) {
					t.Errorf("body = %q, want %q", got, want)
				}
			}
		})
	}

	t.Run("internal in an act", func(t *testing.T) {
		driver := &browser.Fake{FenceAttached: true, ActErr: errors.New(secret)}
		server := testServer(t, driver)
		var session browser.Session
		opened := post(t, server, "/open", opening("https://example.org/"), true)
		if err := json.NewDecoder(opened.Body).Decode(&session); err != nil {
			t.Fatalf("decode session: %v", err)
		}

		got := body(t, post(t, server, "/act", ActRequest{SessionID: string(session.ID), Kind: "click", Ref: "e1"}, true))
		if !strings.Contains(got, "(internal)") || !strings.Contains(got, "may have been done") {
			t.Errorf("body = %q", got)
		}
	})
}
