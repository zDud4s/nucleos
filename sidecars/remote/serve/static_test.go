package serve

import (
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"testing"
)

var nonceRe = regexp.MustCompile(`'nonce-([^']+)'`)

func g2Dist(t *testing.T) string {
	t.Helper()
	dir := t.TempDir()
	write := func(rel, content string) {
		full := filepath.Join(dir, filepath.FromSlash(rel))
		if err := os.MkdirAll(filepath.Dir(full), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(full, []byte(content), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	write("index.html", `<!doctype html><html><head><style nonce="__CSP_NONCE__"></style></head><body>app</body></html>`)
	write("assets/app.js", "console.log('app')")
	write(".secret", "hidden")
	write("sw.js", "self.addEventListener('fetch', () => {})")
	write("manifest.webmanifest", `{"name":"NucleOS"}`)
	write("version.json", `{"build":"0123456789"}`)
	write("offline.html", "<!doctype html><html><body>offline</body></html>")
	write("offline.css", "body{}")
	write("icons/icon-192.png", "\x89PNG\r\n\x1a\n")
	write("docs/index.html", "<html><body>docs home</body></html>")
	write("docs/x/index.html", "<html><body>docs x</body></html>")
	write("docs/_astro/a.css", "body{}")
	write("docs/.hidden/index.html", "hidden docs")
	if err := os.MkdirAll(filepath.Join(dir, "docs", "y"), 0o755); err != nil {
		t.Fatal(err)
	}
	return dir
}

func TestStaticServesIndexWithNonceAndSpaFallback(t *testing.T) {
	cfg := g2Config("http://127.0.0.1:1")
	cfg.DistDir = g2Dist(t)
	gw := g2Gateway(t, cfg)

	nonceOf := func(path string) (nonce, body string) {
		resp := g2Do(t, gw, "GET", path, "", nil)
		if resp.StatusCode != 200 {
			t.Fatalf("%s: status = %d, want 200", path, resp.StatusCode)
		}
		body = g2Body(t, resp)
		m := nonceRe.FindStringSubmatch(resp.Header.Get("Content-Security-Policy"))
		if m == nil {
			t.Fatalf("%s: no nonce in the CSP", path)
		}
		return m[1], body
	}

	n1, body := nonceOf("/")
	if strings.Contains(body, "__CSP_NONCE__") || !strings.Contains(body, `nonce="`+n1+`"`) {
		t.Fatalf("index nonce does not match the CSP nonce %q: %s", n1, body)
	}
	n2, _ := nonceOf("/")
	if n1 == n2 {
		t.Fatal("the nonce repeated across requests")
	}
	// Client-side routes (no file extension) get the index, with their own nonce.
	n3, body := nonceOf("/settings/devices")
	if !strings.Contains(body, `nonce="`+n3+`"`) {
		t.Fatalf("fallback nonce mismatch: %s", body)
	}
	if _, body = nonceOf("/index.html"); strings.Contains(body, "__CSP_NONCE__") {
		t.Fatal("/index.html served the raw placeholder")
	}

	resp := g2Do(t, gw, "GET", "/assets/app.js", "", nil)
	if resp.StatusCode != 200 || g2Body(t, resp) != "console.log('app')" {
		t.Fatalf("asset: status = %d", resp.StatusCode)
	}
	for _, path := range []string{"/assets/missing.js", "/.secret", "/assets/.hidden", "/favicon.ico"} {
		if resp := g2Do(t, gw, "GET", path, "", nil); resp.StatusCode != 404 {
			t.Errorf("%s: status = %d, want 404 (a missing file is not the SPA)", path, resp.StatusCode)
		}
	}
	// A directory is not listed: it is treated as a client route.
	resp = g2Do(t, gw, "GET", "/assets", "", nil)
	if body := g2Body(t, resp); strings.Contains(body, "app.js") {
		t.Fatalf("directory listing leaked: %s", body)
	}
	if resp := g2Do(t, gw, "POST", "/", "", nil); resp.StatusCode != 405 {
		t.Errorf("POST /: status = %d, want 405", resp.StatusCode)
	}
}

func TestStaticServesDirectoryIndexBeforeSpaFallback(t *testing.T) {
	cfg := g2Config("http://127.0.0.1:1")
	cfg.DistDir = g2Dist(t)
	gw := g2Gateway(t, cfg)

	for path, want := range map[string]string{"/docs/": "docs home", "/docs/x/": "docs x"} {
		resp := g2Do(t, gw, "GET", path, "", nil)
		body := g2Body(t, resp)
		if resp.StatusCode != 200 || !strings.Contains(body, want) {
			t.Errorf("%s: status = %d body = %q, want 200 with %q", path, resp.StatusCode, body, want)
		}
		if ct := resp.Header.Get("Content-Type"); ct != "text/html; charset=utf-8" {
			t.Errorf("%s: Content-Type = %q", path, ct)
		}
		if cc := resp.Header.Get("Cache-Control"); cc != "no-cache" {
			t.Errorf("%s: Cache-Control = %q", path, cc)
		}
	}

	for path, want := range map[string]string{"/docs": "/docs/", "/docs?q=1": "/docs/?q=1", "/docs/x": "/docs/x/"} {
		resp := g2Do(t, gw, "GET", path, "", nil)
		if resp.StatusCode != 301 || resp.Header.Get("Location") != want {
			t.Errorf("%s: status = %d Location = %q, want 301 to %q", path, resp.StatusCode, resp.Header.Get("Location"), want)
		}
	}

	// A directory without an index, or a missing one, is still a client route.
	for _, path := range []string{"/docs/y/", "/docs/missing/", "/assets/"} {
		resp := g2Do(t, gw, "GET", path, "", nil)
		if body := g2Body(t, resp); resp.StatusCode != 200 || !strings.Contains(body, "app") || strings.Contains(body, "docs") {
			t.Errorf("%s: status = %d body = %q, want the shell", path, resp.StatusCode, body)
		}
	}

	resp := g2Do(t, gw, "GET", "/docs/_astro/a.css", "", nil)
	if resp.StatusCode != 200 || g2Body(t, resp) != "body{}" {
		t.Errorf("asset under /docs: status = %d", resp.StatusCode)
	}

	resp = g2Do(t, gw, "HEAD", "/docs/", "", nil)
	if resp.StatusCode != 200 || g2Body(t, resp) != "" {
		t.Errorf("HEAD /docs/: status = %d, want 200 with no body", resp.StatusCode)
	}

	for _, path := range []string{"/docs/.hidden/", "/docs/.hidden/index.html"} {
		if resp := g2Do(t, gw, "GET", path, "", nil); resp.StatusCode != 404 {
			t.Errorf("%s: status = %d, want 404", path, resp.StatusCode)
		}
	}

	// A path with doubled slashes must never turn into a redirect to another host.
	resp = g2Do(t, gw, "GET", "//docs", "", nil)
	// The mux cleans it to a same-host path (307), never a scheme-relative one.
	if resp.StatusCode != 307 || resp.Header.Get("Location") != "/docs" {
		t.Errorf("//docs: status = %d Location = %q, want 307 to %q", resp.StatusCode, resp.Header.Get("Location"), "/docs")
	}
}
