package serve

import (
	"net/http"
	"strings"
	"testing"
)

func pwaGateway(t *testing.T) string {
	t.Helper()
	cfg := g2Config("http://127.0.0.1:1")
	cfg.DistDir = g2Dist(t)
	return g2Gateway(t, cfg).URL
}

// pwaGet is a browser's install-time fetch: a chosen Host, and neither a cookie nor the CSRF header.
func pwaGet(t *testing.T, url, host string) *http.Response {
	t.Helper()
	req, err := http.NewRequest("GET", url, nil)
	if err != nil {
		t.Fatal(err)
	}
	req.Host = host
	resp, err := g2Client.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { resp.Body.Close() })
	return resp
}

func TestPwaStaticTypesAndCachingWithoutSession(t *testing.T) {
	gw := pwaGateway(t)
	const immutable = "public, max-age=31536000, immutable"
	for _, c := range []struct{ path, contentType, cacheControl string }{
		{"/manifest.webmanifest", "application/manifest+json", "no-cache"},
		{"/sw.js", "text/javascript; charset=utf-8", "no-cache"},
		{"/version.json", "application/json", "no-cache"},
		{"/offline.html", "text/html; charset=utf-8", "no-cache"},
		{"/offline.css", "text/css; charset=utf-8", "no-cache"},
		{"/assets/app.js", "text/javascript; charset=utf-8", immutable},
		{"/icons/icon-192.png", "image/png", "public, max-age=86400"},
		{"/", "text/html; charset=utf-8", "no-cache"},
		{"/index.html", "text/html; charset=utf-8", "no-cache"},
	} {
		resp := pwaGet(t, gw+c.path, testHost)
		if resp.StatusCode != 200 {
			t.Errorf("%s: status = %d, want 200", c.path, resp.StatusCode)
			continue
		}
		if got := resp.Header.Get("Content-Type"); got != c.contentType {
			t.Errorf("%s: Content-Type = %q, want %q", c.path, got, c.contentType)
		}
		if got := resp.Header.Get("Cache-Control"); got != c.cacheControl {
			t.Errorf("%s: Cache-Control = %q, want %q", c.path, got, c.cacheControl)
		}
	}
}

func TestPwaWrongHostStillRefused(t *testing.T) {
	gw := pwaGateway(t)
	for _, path := range []string{"/manifest.webmanifest", "/sw.js", "/icons/icon-192.png", "/assets/app.js"} {
		if resp := pwaGet(t, gw+path, "evil.example"); resp.StatusCode != http.StatusMisdirectedRequest {
			t.Errorf("%s: status = %d, want 421", path, resp.StatusCode)
		}
	}
}

func TestPwaIndexCsp(t *testing.T) {
	resp := pwaGet(t, pwaGateway(t)+"/", testHost)
	policy := resp.Header.Get("Content-Security-Policy")
	m := nonceRe.FindStringSubmatch(policy)
	if m == nil {
		t.Fatalf("no nonce in the CSP: %s", policy)
	}
	if body := g2Body(t, resp); !strings.Contains(body, `nonce="`+m[1]+`"`) {
		t.Errorf("index nonce does not match the CSP nonce %q: %s", m[1], body)
	}
	for _, part := range []string{"manifest-src 'self'", "worker-src 'self' blob:"} {
		if !strings.Contains(policy, part) {
			t.Errorf("CSP lacks %q: %s", part, policy)
		}
	}
	for _, banned := range []string{"unsafe-inline", "*"} {
		if strings.Contains(policy, banned) {
			t.Errorf("CSP contains %q: %s", banned, policy)
		}
	}
}

func TestPwaLeavesDynamicRoutesUnchanged(t *testing.T) {
	cfg := g2Config("http://127.0.0.1:1")
	cfg.DistDir = g2Dist(t)
	gw := g2Gateway(t, cfg)
	for _, c := range []struct {
		path   string
		status int
		code   string
	}{
		{"/api/x", 401, "session_invalid"},
		{"/auth/x", 404, "not_found"},
	} {
		resp := g2Do(t, gw, "GET", c.path, "", nil)
		if body := g2Body(t, resp); resp.StatusCode != c.status || !strings.Contains(body, c.code) {
			t.Errorf("%s: status = %d body = %q, want %d %s", c.path, resp.StatusCode, body, c.status, c.code)
		}
		if got := resp.Header.Get("Cache-Control"); got != "no-store" {
			t.Errorf("%s: Cache-Control = %q, want no-store", c.path, got)
		}
		// Unlike the static files, these still require the CSRF header.
		if resp := pwaGet(t, gw.URL+c.path, testHost); resp.StatusCode != 403 {
			t.Errorf("%s without CSRF: status = %d, want 403", c.path, resp.StatusCode)
		}
	}
}

func TestPwaMissingAndDotfilesStay404(t *testing.T) {
	gw := pwaGateway(t)
	for _, path := range []string{"/.secret", "/icons/.hidden", "/sw.js.map", "/icons/missing.png", "/assets/missing.js"} {
		resp := pwaGet(t, gw+path, testHost)
		if resp.StatusCode != 404 {
			t.Errorf("%s: status = %d, want 404", path, resp.StatusCode)
		}
		if got := resp.Header.Get("Content-Type"); got != "application/json" {
			t.Errorf("%s: Content-Type = %q, want the JSON error", path, got)
		}
		if got := resp.Header.Get("Cache-Control"); got != "" {
			t.Errorf("%s: a missing file must not be cacheable, Cache-Control = %q", path, got)
		}
	}
}
