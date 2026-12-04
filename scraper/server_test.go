package scraper

import (
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"testing"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

// TestMirrorHandlerNextApp drives the handler the way a Next.js client does
// against a mirror holding leads.html, leads.rsc, a /customers page that is
// also a directory, and an image.
func TestMirrorHandlerNextApp(t *testing.T) {
	const leadsPage = "leads page"
	rscRequest := map[string]string{rscHeader: "1"}
	handler := mirrorHandler(writeMirror(t, map[string]string{
		"index.html":        "home page",
		"leads.html":        leadsPage,
		"leads.rsc":         "leads payload",
		"customers.html":    "customers page",
		"customers/23.html": "customer 23",
		"apps/stripe.png":   "png",
	}))

	tests := []struct {
		name        string
		target      string
		header      map[string]string
		status      int
		body        string
		contentType string
	}{
		{name: "root", target: "/", status: http.StatusOK, body: "home page"},
		{name: "clean page URL", target: "/leads", status: http.StatusOK, body: leadsPage},
		{name: "page that is also a directory", target: "/customers", status: http.StatusOK, body: "customers page"},
		{name: "nested clean page URL", target: "/customers/23", status: http.StatusOK, body: "customer 23"},
		{name: "html file URL", target: "/leads.html", status: http.StatusOK, body: leadsPage},
		{
			name: "RSC payload", target: "/leads?_rsc=abc", header: rscRequest,
			status: http.StatusOK, body: "leads payload", contentType: rscContentType,
		},
		{name: "missing RSC payload", target: "/customers?_rsc=abc", header: rscRequest, status: http.StatusNotFound},
		{
			name: "segment prefetch", target: "/leads?_rsc=abc",
			header: map[string]string{rscHeader: "1", "Next-Router-Prefetch": "1", "Next-Router-Segment-Prefetch": "/_tree"},
			status: http.StatusNoContent,
		},
		{name: "image optimizer", target: "/_next/image?url=%2Fapps%2Fstripe.png&w=64&q=75", status: http.StatusOK, body: "png"},
		{name: "traversal", target: "/_next/image?url=%2F..%2F..%2Fetc%2Fpasswd&w=64", status: http.StatusNotFound},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			req := httptest.NewRequestWithContext(t.Context(), http.MethodGet, tt.target, nil)
			for key, value := range tt.header {
				req.Header.Set(key, value)
			}
			rec := httptest.NewRecorder()
			handler.ServeHTTP(rec, req)

			assert.Equal(t, tt.status, rec.Code)
			if tt.body != "" {
				assert.Equal(t, tt.body, rec.Body.String())
			}
			if tt.contentType != "" {
				assert.Equal(t, tt.contentType, rec.Header().Get("Content-Type"))
			}
		})
	}
}

// writeMirror writes files (slash-separated path → content) into a temporary
// mirror directory and returns its root.
func writeMirror(t *testing.T, files map[string]string) string {
	t.Helper()
	root := t.TempDir()
	for name, content := range files {
		file := filepath.Join(root, filepath.FromSlash(name))
		require.NoError(t, os.MkdirAll(filepath.Dir(file), 0o755))
		require.NoError(t, os.WriteFile(file, []byte(content), 0o600))
	}
	return root
}
