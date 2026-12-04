package scraper

import (
	"context"
	"fmt"
	"mime"
	"net/http"
	"net/url"
	"os"
	"path"
	"path/filepath"
	"strings"
	"time"

	"github.com/cornelk/gotokit/log"
)

// set more mime types in the browser, this for example fixes .asp files not being
// downloaded but handled as html.
var mimeTypes = map[string]string{
	".asp":  "text/html; charset=utf-8",
	".wasm": "application/wasm",
}

// ServeDirectory serves a directory on a given port as a web server.
func ServeDirectory(ctx context.Context, path string, port int16, logger *log.Logger) error {
	mux := http.NewServeMux()
	mux.Handle("/", mirrorHandler(path)) // server root by file system

	// update mime types
	for ext, mt := range mimeTypes {
		if err := mime.AddExtensionType(ext, mt); err != nil {
			return fmt.Errorf("adding mime type '%s': %w", ext, err)
		}
	}

	fullAddr := fmt.Sprintf("http://127.0.0.1:%d", port)
	logger.Info("Serving directory...",
		log.String("path", path),
		log.String("address", fullAddr))

	server := &http.Server{
		Addr:              fmt.Sprintf("127.0.0.1:%d", port),
		Handler:           mux,
		ReadHeaderTimeout: 10 * time.Second,
	}

	serverErr := make(chan error, 1)
	go func() {
		serverErr <- server.ListenAndServe()
	}()

	select {
	case <-ctx.Done():
		//nolint: contextcheck
		if err := server.Shutdown(context.Background()); err != nil {
			return fmt.Errorf("shutting down webserver: %w", err)
		}
		return nil

	case err := <-serverErr:
		return fmt.Errorf("starting webserver: %w", err)
	}
}

// mirrorHandler serves a downloaded mirror rooted at root. On top of plain
// files it answers the requests a Next.js client makes: clean page URLs, RSC
// payload fetches, segment prefetches and image optimizer URLs.
func mirrorHandler(root string) http.Handler {
	files := http.FileServer(http.Dir(root))
	isFile := func(urlPath string) bool {
		info, err := os.Stat(mirrorFilePath(root, urlPath))
		return err == nil && !info.IsDir()
	}

	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		// The mirror only holds full-page RSC payloads. Answering a segment
		// prefetch with one makes the client router re-request it in a loop;
		// no content makes it skip the prefetch and fetch the page on click.
		if r.Header.Get("Next-Router-Segment-Prefetch") != "" {
			w.WriteHeader(http.StatusNoContent)
			return
		}

		target, kind := resolveMirrorPath(r.URL, r.Header.Get(rscHeader) == "1", isFile)
		switch kind {
		case mirrorMissingRSC:
			// The client router falls back to a full page load.
			http.NotFound(w, r)
		case mirrorFile:
			files.ServeHTTP(w, r)
		case mirrorRSC:
			w.Header().Set("Content-Type", rscContentType)
			w.Header().Set("Vary", rscHeader)
			http.ServeFile(w, r, mirrorFilePath(root, target))
		case mirrorMapped:
			http.ServeFile(w, r, mirrorFilePath(root, target))
		}
	})
}

// mirrorTarget classifies how a request maps onto the mirror.
type mirrorTarget int

const (
	mirrorFile       mirrorTarget = iota // serve the request path as-is
	mirrorMapped                         // serve another file of the mirror
	mirrorRSC                            // serve a saved RSC payload
	mirrorMissingRSC                     // RSC request without a saved payload
)

// resolveMirrorPath maps a request onto the mirror's files. isFile reports
// whether a URL path names a regular file in the mirror.
func resolveMirrorPath(u *url.URL, rsc bool, isFile func(urlPath string) bool) (string, mirrorTarget) {
	if rsc {
		payload := getPageFilePathWithExt(u, rscExtension)
		if isFile(payload) {
			return payload, mirrorRSC
		}
		return "", mirrorMissingRSC
	}

	if src, ok := nextImageSource(u); ok && src.Host == u.Host && isFile(src.Path) {
		return src.Path, mirrorMapped
	}

	// Clean page URLs (/leads) map to the saved page file (leads.html). The
	// file is checked before the path itself because /customers can be both
	// a page and the directory of /customers/23.
	if path.Ext(u.Path) == "" && !isFile(u.Path) {
		page := getPageFilePathWithExt(u, PageExtension)
		if isFile(page) {
			return page, mirrorMapped
		}
	}
	return u.Path, mirrorFile
}

// mirrorFilePath converts a URL path to a file path under root. Cleaning the
// rooted path keeps ".." segments from escaping root.
func mirrorFilePath(root, urlPath string) string {
	return filepath.Join(root, filepath.FromSlash(path.Clean("/"+strings.TrimPrefix(urlPath, "/"))))
}
