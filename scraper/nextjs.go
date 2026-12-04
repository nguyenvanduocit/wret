package scraper

import (
	"bytes"
	"context"
	"net/url"
	"path"
	"regexp"
	"strings"

	"github.com/cornelk/gotokit/log"
)

// Next.js apps only run offline when the mirror keeps the URLs the client
// runtime expects: Turbopack registers each chunk under its literal script
// src and waits for the root-absolute "/_next/..." key, and the app router
// matches location.pathname ("/leads", not "/leads.html") against its routes.
// A detected Next.js app is therefore mirrored with its HTML unmodified and
// must be browsed through `goscrape --serve`, which maps clean URLs and RSC
// requests onto the saved files.

const (
	// rscExtension is the file extension of a saved React Server Components
	// payload, written next to the page's .html file.
	rscExtension = ".rsc"
	// rscHeader is the request header the Next.js client router sends to
	// ask for a page's RSC payload instead of its HTML.
	rscHeader = "RSC"
	// rscContentType is the media type Next.js uses for RSC payloads.
	rscContentType = "text/x-component"
	// nextImagePath is the Next.js image optimizer endpoint.
	nextImagePath = "/_next/image"
)

// nextStaticRefPattern matches build output paths. The character class stops
// at quotes and backslashes, so it also finds paths inside the escaped
// strings of inline RSC payloads (self.__next_f.push([1,"...\"/_next/..\"..."])).
var nextStaticRefPattern = regexp.MustCompile(`/_next/static/[A-Za-z0-9_\-./~%@+]+`)

// isNextApp reports whether an HTML page was rendered by Next.js: it loads
// build output from /_next/static/ and carries either the App Router RSC
// payload (self.__next_f) or the Pages Router data blob (__NEXT_DATA__).
func isNextApp(page []byte) bool {
	return bytes.Contains(page, []byte("/_next/static/")) &&
		(bytes.Contains(page, []byte("self.__next_f")) || bytes.Contains(page, []byte("__NEXT_DATA__")))
}

// isAppRouterPage reports whether a Next.js page uses the App Router, whose
// client navigations fetch an RSC payload for the target URL.
func isAppRouterPage(page []byte) bool {
	return bytes.Contains(page, []byte("self.__next_f"))
}

// nextStaticRefs returns the distinct /_next/static/ paths found in content.
func nextStaticRefs(content []byte) []string {
	matches := nextStaticRefPattern.FindAll(content, -1)
	seen := make(map[string]struct{}, len(matches))
	refs := make([]string, 0, len(matches))
	for _, m := range matches {
		ref := strings.TrimRight(string(m), "./")
		// Only files: directory prefixes used to build chunk URLs at runtime
		// would just 404.
		if _, ok := seen[ref]; ok || path.Ext(ref) == "" {
			continue
		}
		seen[ref] = struct{}{}
		refs = append(refs, ref)
	}
	return refs
}

// nextImageSource returns the original image behind a Next.js image
// optimizer URL (/_next/image?url=/photo.png&w=640&q=75).
func nextImageSource(u *url.URL) (*url.URL, bool) {
	if u.Path != nextImagePath {
		return nil, false
	}
	src := u.Query().Get("url")
	if src == "" {
		return nil, false
	}
	resolved, err := u.Parse(src)
	if err != nil {
		return nil, false
	}
	return resolved, true
}

// detectNextApp switches the scraper into Next.js mode when the start page
// is a Next.js app. Markdown output has no client runtime, so it keeps the
// regular mode.
func (s *Scraper) detectNextApp(u *url.URL, page []byte, fileExtension string) {
	if fileExtension != "" || s.config.Markdown || !isNextApp(page) {
		return
	}
	s.nextApp.Store(true)
	s.logger.Info("Next.js app detected: keeping original URLs and saving RSC payloads, browse the result with --serve",
		log.String("url", u.String()))
}

// handleNextPage downloads what a Next.js page needs beyond its HTML: the
// build files its inline RSC payload references and, for App Router pages,
// the RSC payload the client router fetches when navigating to it.
func (s *Scraper) handleNextPage(ctx context.Context, u *url.URL, page []byte) {
	s.submitNextStaticRefs(u, page)
	if !isAppRouterPage(page) {
		return
	}

	payload, err := s.rscDownloader(ctx, u)
	if err != nil {
		s.logger.Warn("Downloading RSC payload failed, client navigation to this page will reload it",
			log.String("url", u.String()),
			log.Err(err))
		s.addFailedURL(u.String()+" (RSC payload)", err)
		return
	}

	filePath := strings.TrimSuffix(s.getFilePath(u, true), s.pageExtension()) + rscExtension
	if err := s.fileWriter(filePath, payload); err != nil {
		s.logger.Error("Writing RSC payload failed",
			log.String("url", u.String()),
			log.String("file", filePath),
			log.Err(err))
		s.addFailedURL(u.String()+" (RSC payload)", err)
		return
	}
	s.submitNextStaticRefs(u, payload)
}

// submitNextStaticRefs queues every /_next/static/ file referenced in content.
func (s *Scraper) submitNextStaticRefs(base *url.URL, content []byte) {
	refs := nextStaticRefs(content)
	urls := make([]*url.URL, 0, len(refs))
	for _, ref := range refs {
		u, err := base.Parse(ref)
		if err != nil {
			continue
		}
		urls = append(urls, u)
	}
	s.enqueueAssets(urls)
}
