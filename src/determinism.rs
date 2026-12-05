//! The script that makes a page deterministic (fixed random seed, pinned clock), and
//! the pure HTML edits that deliver it through `wret serve`.
//!
//! Browser capture and verify run it before any page script; `serve` cannot hook the
//! browser, so it inserts the same script into replayed HTML.

/// Runs before any page script in every document, so values a page makes up in
/// the browser come out the same in capture and verify and the replica is asked
/// for what was recorded:
/// - `Math.random`, `crypto.getRandomValues`, `crypto.randomUUID` draw from a
///   PRNG with a fixed seed (ids such as `/builder/<random>`);
/// - `Date` starts at `clock_ms` and runs from there (`?2026-11-5-7-24` cache
///   busters); with `None` the real `Date` stays untouched.
pub fn page_determinism_js(clock_ms: Option<i64>) -> String {
    let clock = clock_ms.map_or("null".to_string(), |ms| ms.to_string());
    format!("(() => {{ const CLOCK_MS = {clock}; {PAGE_DETERMINISM_JS} }})()")
}

const PAGE_DETERMINISM_JS: &str = r#"
  if (CLOCK_MS !== null) {
    const RealDate = Date;
    const started = performance.now();
    const now = () => CLOCK_MS + Math.floor(performance.now() - started);
    class PinnedDate extends RealDate {
      constructor(...args) {
        if (args.length === 0) super(now()); else super(...args);
      }
      static now() { return now(); }
    }
    globalThis.Date = new Proxy(PinnedDate, {
      apply: () => new RealDate(now()).toString(),
    });
  }

  let seed = 0x2545f491;
  const next = () => {
    seed = (seed + 0x6d2b79f5) | 0;
    let t = Math.imul(seed ^ (seed >>> 15), seed | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
  Math.random = next;
  const c = globalThis.crypto;
  if (!c) return;
  const fill = (arr) => {
    const bytes = new Uint8Array(arr.buffer, arr.byteOffset, arr.byteLength);
    for (let i = 0; i < bytes.length; i++) bytes[i] = Math.floor(next() * 256);
    return arr;
  };
  c.getRandomValues = fill;
  if (c.randomUUID) c.randomUUID = () => {
    const b = fill(new Uint8Array(16));
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    const h = Array.from(b, (x) => x.toString(16).padStart(2, '0')).join('');
    return `${h.slice(0, 8)}-${h.slice(8, 12)}-${h.slice(12, 16)}-${h.slice(16, 20)}-${h.slice(20)}`;
  };
"#;

/// Inserts `<script>{script}</script>` right after the opening `<head …>` tag, or after
/// the meta that declares the encoding when one opens the head (browsers read the
/// charset from the first 1024 bytes only, so the script must not push it out); without
/// `<head>`, after `<html …>`; without either, after the prologue (UTF-8 BOM,
/// whitespace, comments, doctype: a script before the doctype would put the page in
/// quirks mode) and any encoding meta that follows it. Bytes are scanned, not decoded.
pub fn inject_script(html: &[u8], script: &str) -> Vec<u8> {
    let at = match open_tag(html, b"head") {
        Some((_, end)) => after_encoding_meta(html, end),
        None => match open_tag(html, b"html") {
            Some((_, end)) => end,
            None => after_encoding_meta(html, prologue_end(html)),
        },
    };
    let tag = format!("<script>{script}</script>");
    let mut out = Vec::with_capacity(html.len() + tag.len());
    out.extend_from_slice(&html[..at]);
    out.extend_from_slice(tag.as_bytes());
    out.extend_from_slice(&html[at..]);
    out
}

/// Removes `<meta http-equiv="Content-Security-Policy" …>` tags (any case, either
/// quote style, or unquoted).
pub fn strip_csp_meta(html: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(html.len());
    let mut from = 0;
    while let Some((start, end)) = open_tag(&html[from..], b"meta") {
        let (start, end) = (from + start, from + end);
        out.extend_from_slice(&html[from..start]);
        if !is_csp_meta(&html[start..end]) {
            out.extend_from_slice(&html[start..end]);
        }
        from = end;
    }
    out.extend_from_slice(&html[from..]);
    out
}

/// End of what may come before the first element: a UTF-8 BOM, then any run of
/// whitespace, comments and the doctype.
fn prologue_end(html: &[u8]) -> usize {
    let mut i = if html.starts_with(BOM) { BOM.len() } else { 0 };
    loop {
        let rest = &html[i..];
        let starts = |p: &[u8]| rest.len() >= p.len() && rest[..p.len()].eq_ignore_ascii_case(p);
        let skip = if rest.first().is_some_and(u8::is_ascii_whitespace) {
            Some(1)
        } else if starts(b"<!--") {
            rest.windows(3).position(|w| w == b"-->").map(|n| n + 3)
        } else if starts(b"<!doctype") {
            rest.iter().position(|&c| c == b'>').map(|n| n + 1)
        } else {
            None
        };
        match skip {
            Some(n) => i += n,
            None => return i,
        }
    }
}

/// Where the script goes inside a head that starts at `head_end`: after the last
/// encoding-declaring meta seen before the first `<script`, `<link`, `<style` or
/// `</head`; `head_end` when there is none.
fn after_encoding_meta(html: &[u8], head_end: usize) -> usize {
    let mut at = head_end;
    let mut i = head_end;
    while let Some(off) = html[i..].iter().position(|&c| c == b'<') {
        let start = i + off;
        let rest = &html[start..];
        let starts = |p: &[u8]| rest.len() >= p.len() && rest[..p.len()].eq_ignore_ascii_case(p);
        if starts(b"<script") || starts(b"<link") || starts(b"<style") || starts(b"</head") {
            break;
        }
        if starts(b"<!--") {
            match rest.windows(3).position(|w| w == b"-->") {
                Some(n) => i = start + n + 3,
                None => break,
            }
            continue;
        }
        // Any element other than meta/title/base ends the part where an encoding
        // declaration may sit (a page without <head> goes on into its body).
        let element = rest.get(1).is_some_and(u8::is_ascii_alphabetic);
        if element && !(starts(b"<meta") || starts(b"<title") || starts(b"<base")) {
            break;
        }
        // Only a tag starting here can be the meta; open_tag on all of `rest` at
        // every `<` would make the scan quadratic.
        let meta = if starts(b"<meta") {
            open_tag(rest, b"meta")
        } else {
            None
        };
        match meta {
            Some((0, end)) => {
                if declares_encoding(&rest[..end]) {
                    at = start + end;
                }
                i = start + end;
            }
            _ => i = start + 1,
        }
    }
    at
}

fn declares_encoding(meta: &[u8]) -> bool {
    let lower = meta.to_ascii_lowercase();
    let has = |needle: &[u8]| lower.windows(needle.len()).any(|w| w == needle);
    has(b"charset") || (has(b"http-equiv") && has(b"content-type"))
}

const BOM: &[u8] = b"\xEF\xBB\xBF";

/// Span `(start, end)` of the first `<name …>` start tag, name matched ASCII
/// case-insensitively and only as a whole word (`head` is not `header`). Quoted
/// attribute values may contain `>`.
fn open_tag(html: &[u8], name: &[u8]) -> Option<(usize, usize)> {
    let mut i = 0;
    while i + name.len() < html.len() {
        let is_tag = html[i] == b'<'
            && html[i + 1..i + 1 + name.len()].eq_ignore_ascii_case(name)
            && html
                .get(i + 1 + name.len())
                .is_some_and(|c| c.is_ascii_whitespace() || matches!(c, b'>' | b'/'));
        if is_tag {
            let mut quote = None;
            for (j, &c) in html.iter().enumerate().skip(i + 1 + name.len()) {
                match (quote, c) {
                    (None, b'>') => return Some((i, j + 1)),
                    (None, b'"' | b'\'') => quote = Some(c),
                    (Some(q), _) if c == q => quote = None,
                    _ => {}
                }
            }
            return None;
        }
        i += 1;
    }
    None
}

fn is_csp_meta(tag: &[u8]) -> bool {
    let lower = tag.to_ascii_lowercase();
    let Some(at) = lower.windows(10).position(|w| w == b"http-equiv") else {
        return false;
    };
    let rest = lower[at + 10..].trim_ascii_start();
    let Some(rest) = rest.strip_prefix(b"=") else {
        return false;
    };
    let rest = rest.trim_ascii_start();
    let rest = rest
        .strip_prefix(b"\"")
        .or_else(|| rest.strip_prefix(b"'"))
        .unwrap_or(rest);
    rest.starts_with(b"content-security-policy")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_follows_an_uppercase_head_tag() {
        let out = inject_script(b"<!doctype html><HEAD lang=x><title>t</title>", "S");
        assert_eq!(
            out,
            b"<!doctype html><HEAD lang=x><script>S</script><title>t</title>"
        );
    }

    #[test]
    fn script_follows_the_charset_meta_that_opens_the_head() {
        let out = inject_script(b"<head>\n<meta charset=utf-8><title>t</title>", "S");
        assert_eq!(
            out,
            b"<head>\n<meta charset=utf-8><script>S</script><title>t</title>"
        );
        let out = inject_script(
            br#"<head><META http-equiv="Content-Type" content="text/html"><meta name="a"><title>t"#,
            "S",
        );
        assert_eq!(
            out,
            br#"<head><META http-equiv="Content-Type" content="text/html"><script>S</script><meta name="a"><title>t"#
        );
    }

    #[test]
    fn a_meta_after_a_script_does_not_move_the_insertion() {
        let html = b"<head><script src=a></script><meta charset=utf-8>";
        assert_eq!(
            inject_script(html, "S"),
            b"<head><script>S</script><script src=a></script><meta charset=utf-8>"
        );
        let html = b"<head><link rel=x><meta charset=utf-8>";
        assert_eq!(
            inject_script(html, "S"),
            b"<head><script>S</script><link rel=x><meta charset=utf-8>"
        );
    }

    #[test]
    fn a_meta_without_encoding_keeps_the_script_after_head() {
        let html = b"<head><meta name=viewport content=w><title>t</title>";
        assert_eq!(
            inject_script(html, "S"),
            b"<head><script>S</script><meta name=viewport content=w><title>t</title>"
        );
    }

    #[test]
    fn head_is_not_confused_with_header() {
        let out = inject_script(b"<html><header>h</header>", "S");
        assert_eq!(out, b"<html><script>S</script><header>h</header>");
    }

    #[test]
    fn without_head_the_script_follows_html() {
        let out = inject_script(b"<html lang=en><body>x</body>", "S");
        assert_eq!(out, b"<html lang=en><script>S</script><body>x</body>");
    }

    #[test]
    fn a_bare_fragment_gets_the_script_after_the_bom() {
        let out = inject_script(b"\xEF\xBB\xBFhello", "S");
        assert_eq!(out, b"\xEF\xBB\xBF<script>S</script>hello");
        assert_eq!(inject_script(b"hi", "S"), b"<script>S</script>hi");
    }

    #[test]
    fn without_head_or_html_the_script_follows_the_doctype() {
        let out = inject_script(b"<!doctype html><title>x</title>", "S");
        assert_eq!(out, b"<!doctype html><script>S</script><title>x</title>");
        let out = inject_script(b"<!-- c -->\n<!DOCTYPE html>\n<title>x</title>", "S");
        assert_eq!(
            out,
            b"<!-- c -->\n<!DOCTYPE html>\n<script>S</script><title>x</title>"
        );
        let out = inject_script(b"\xEF\xBB\xBF <!doctype html>\xFF<p>", "S");
        assert_eq!(
            out,
            b"\xEF\xBB\xBF <!doctype html><script>S</script>\xFF<p>"
        );
    }

    #[test]
    fn without_head_or_html_the_script_follows_a_leading_charset_meta() {
        let out = inject_script(br#"<!doctype html><meta charset="utf-8"><title>x"#, "S");
        assert_eq!(
            out,
            br#"<!doctype html><meta charset="utf-8"><script>S</script><title>x"#
        );
    }

    #[test]
    fn a_comment_holding_a_meta_is_skipped() {
        let html = b"<head><!-- <meta charset=x> --><meta charset=utf-8><title>t";
        assert_eq!(
            inject_script(html, "S"),
            b"<head><!-- <meta charset=x> --><meta charset=utf-8><script>S</script><title>t"
        );
        let html = b"<head><!-- <meta charset=x> -->";
        assert_eq!(
            inject_script(html, "S"),
            b"<head><script>S</script><!-- <meta charset=x> -->"
        );
    }

    #[test]
    fn uppercase_script_and_end_of_head_stop_the_scan() {
        let html = b"<head><SCRIPT>a</SCRIPT><meta charset=utf-8>";
        assert_eq!(
            inject_script(html, "S"),
            b"<head><script>S</script><SCRIPT>a</SCRIPT><meta charset=utf-8>"
        );
        let html = b"<head></head><body><meta charset=utf-8>";
        assert_eq!(
            inject_script(html, "S"),
            b"<head><script>S</script></head><body><meta charset=utf-8>"
        );
    }

    #[test]
    fn bytes_outside_the_insertion_are_unchanged() {
        let out = inject_script(b"<head>\xFF\xFE\x80</head>", "S");
        assert_eq!(out, b"<head><script>S</script>\xFF\xFE\x80</head>");
    }

    #[test]
    fn csp_meta_goes_in_both_quote_styles_and_other_metas_stay() {
        let html = br#"<meta charset="utf-8"><META HTTP-EQUIV="Content-Security-Policy" content="a 'b'"><meta http-equiv='content-security-policy' content='x'><meta name="viewport" content="w"><p>x</p>"#;
        let out = strip_csp_meta(html);
        assert_eq!(
            out,
            br#"<meta charset="utf-8"><meta name="viewport" content="w"><p>x</p>"#
        );
    }

    #[test]
    fn large_body_without_head_or_meta_is_scanned_in_linear_time() {
        let mut html = b"<!doctype html><title>t</title>".to_vec();
        for _ in 0..125_000 {
            html.extend_from_slice(b"<p>x</p>");
        }
        html.extend_from_slice(b"<script>1</script>");
        let started = std::time::Instant::now();
        let out = inject_script(&html, "S");
        assert!(out.starts_with(b"<!doctype html><script>S</script><title>"));
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }
}
