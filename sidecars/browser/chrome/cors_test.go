package chrome

import (
	"context"
	"encoding/json"
	"net/http"
	"strings"
	"testing"
)

// TestTheCorsRuleIsTheBrowsersOwn. The ferry makes the request a page's own `fetch` would have made,
// so who may READ the answer must be decided exactly as a browser does: narrower blanks working
// pages, wider hands a page data no browser would. The last row matters most: a wildcard together
// with credentials is the one pair CORS does not allow.
func TestTheCorsRuleIsTheBrowsersOwn(t *testing.T) {
	const page = "https://app.example.com"

	for _, one := range []struct {
		name         string
		allow        string
		credentials  string
		credentialed bool
		read         bool
	}{
		{name: "nothing said", read: false},
		{name: "open to everyone", allow: "*", read: true},
		{name: "open to this page", allow: page, read: true},
		{name: "open to a different page", allow: "https://other.example.com", read: false},
		{name: "credentialed and named and allowed", allow: page, credentials: "true", credentialed: true, read: true},
		{name: "credentialed but not allowed", allow: page, credentialed: true, read: false},
		{name: "credentialed against a wildcard", allow: "*", credentials: "true", credentialed: true, read: false},
	} {
		t.Run(one.name, func(t *testing.T) {
			header := http.Header{}
			if one.allow != "" {
				header.Set("Access-Control-Allow-Origin", one.allow)
			}
			if one.credentials != "" {
				header.Set("Access-Control-Allow-Credentials", one.credentials)
			}

			err := corsAllows(header, page, one.credentialed)
			if one.read && err != nil {
				t.Fatalf("a browser would have read this: %v", err)
			}
			if !one.read && err == nil {
				t.Fatal("a browser would have refused this")
			}
			if err != nil && strings.TrimSpace(err.Error()) == "" {
				t.Error("a refusal with nothing in it is the silence this whole layer exists to end")
			}
		})
	}
}

// TestACookieGoesBackIntoTheProfileAsItWasSent. The ferry's request is made outside the browser, so
// the cookies the server sets are put back by hand and SameSite must survive: Chromium treats an
// unspecified one as Lax, so a dropped SameSite=None silently narrows the cookie. Nothing fails at
// the time; the symptom is a later cross-site request that lost its login.
func TestACookieGoesBackIntoTheProfileAsItWasSent(t *testing.T) {
	for _, one := range []struct {
		name string
		mode http.SameSite
		want any
	}{
		{name: "none", mode: http.SameSiteNoneMode, want: "None"},
		{name: "lax", mode: http.SameSiteLaxMode, want: "Lax"},
		{name: "strict", mode: http.SameSiteStrictMode, want: "Strict"},
		// Not stated is not the same as stating a default, and inventing one here would be this bug
		// with the sign flipped.
		{name: "unstated", mode: http.SameSiteDefaultMode, want: nil},
	} {
		t.Run(one.name, func(t *testing.T) {
			fake, driver := connected(t)
			driver.keepCookies(context.Background(), "S1", "https://example.org/api", []*http.Cookie{
				{Name: "session", Value: "abc", SameSite: one.mode, Secure: true, HttpOnly: true},
			})

			var set map[string]any
			for _, call := range fake.Calls() {
				if call.Method != "Network.setCookies" {
					continue
				}
				var params struct {
					Cookies []map[string]any `json:"cookies"`
				}
				if err := json.Unmarshal(call.Params, &params); err != nil || len(params.Cookies) == 0 {
					continue
				}
				set = params.Cookies[0]
			}
			if set == nil {
				t.Fatalf("the cookie was never put back; calls were %v", fake.Methods())
			}
			if got := set["sameSite"]; got != one.want {
				t.Errorf("the server said %v and the profile was given %v", one.want, got)
			}
		})
	}
}

// TestAStreamIsRecognisedByWhatTheServerCalledIt. The media type is parsed, not substring-matched:
// `text/event-stream; charset=utf-8` is the same declaration as the bare type, and a miss turns an
// immediate refusal into a timeout thirty seconds later.
func TestAStreamIsRecognisedByWhatTheServerCalledIt(t *testing.T) {
	for _, one := range []struct {
		header string
		stream bool
	}{
		{header: "text/event-stream", stream: true},
		{header: "text/event-stream; charset=utf-8", stream: true},
		{header: "TEXT/EVENT-STREAM", stream: true},
		{header: " text/event-stream ", stream: true},
		{header: "text/html; charset=utf-8", stream: false},
		{header: "application/json", stream: false},
		{header: "", stream: false},
		{header: "nonsense", stream: false},
	} {
		if got := streaming(one.header); got != one.stream {
			t.Errorf("%q was read as stream=%v", one.header, got)
		}
	}
}
