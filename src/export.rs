//! Export core: pure mapping from recorded URLs to files on disk.

use std::path::PathBuf;

use percent_encoding::percent_decode_str;
use url::Url;

use crate::archive::sha256_hex;

const MAX_SEGMENT_BYTES: usize = 100;
const KEPT_SEGMENT_BYTES: usize = 80;

fn hex8(text: &str) -> String {
    sha256_hex(text.as_bytes()).chars().take(8).collect()
}

fn sanitize_char(c: char) -> char {
    if c.is_control() || "/\\:*?\"<>|".contains(c) {
        '_'
    } else {
        c
    }
}

/// Percent-decode and sanitize one path segment; `None` when nothing is left.
fn clean_segment(raw: &str) -> Option<String> {
    let decoded = percent_decode_str(raw).decode_utf8_lossy();
    if matches!(decoded.as_ref(), "" | "." | "..") {
        return None;
    }
    let mut segment: String = decoded.chars().map(sanitize_char).collect();
    if segment.len() > MAX_SEGMENT_BYTES {
        let mut end = KEPT_SEGMENT_BYTES;
        while !segment.is_char_boundary(end) {
            end -= 1;
        }
        segment = format!("{}~{}", &segment[..end], hex8(&decoded));
    }
    Some(segment)
}

/// Relative file path `assets/<host>[_<port>]/<path>` for a recorded URL.
/// `None` for anything that is not http(s).
#[cfg_attr(not(test), expect(dead_code))]
pub fn asset_path(url: &str) -> Option<PathBuf> {
    let parsed = Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?;
    let host_dir = match parsed.port() {
        Some(port) => format!("{host}_{port}"),
        None => host.to_string(),
    };
    let host_dir: String = host_dir.chars().map(sanitize_char).collect();

    let raw_path = parsed.path();
    let mut segments: Vec<String> = raw_path.split('/').filter_map(clean_segment).collect();
    if raw_path.ends_with('/') || segments.is_empty() {
        segments.push("index.html".to_string());
    }
    if let (Some(query), Some(last)) = (parsed.query(), segments.last_mut()) {
        let tag = hex8(query);
        *last = match last.rfind('.') {
            Some(dot) => format!("{}~{tag}{}", &last[..dot], &last[dot..]),
            None => format!("{last}~{tag}"),
        };
    }

    let mut path = PathBuf::from("assets");
    path.push(host_dir);
    path.extend(segments);
    Some(path)
}

/// Make paths that differ only by ASCII case distinct, for case-insensitive
/// file systems. `paths[i]` belongs to `urls[i]`; the caller passes url-sorted
/// order, so the later path of a clash gets `~<8 hex of its url>`.
#[cfg_attr(not(test), expect(dead_code))]
pub fn dedupe_case(paths: &mut [PathBuf], urls: &[String]) {
    let mut seen = std::collections::HashSet::new();
    for (path, url) in paths.iter_mut().zip(urls) {
        if seen.insert(path.to_string_lossy().to_ascii_lowercase()) {
            continue;
        }
        let tag = hex8(url);
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let renamed = match name.rfind('.') {
            Some(dot) => format!("{}~{tag}{}", &name[..dot], &name[dot..]),
            None => format!("{name}~{tag}"),
        };
        path.set_file_name(renamed);
        seen.insert(path.to_string_lossy().to_ascii_lowercase());
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Component, Path};

    use super::*;

    fn p(url: &str) -> Option<String> {
        asset_path(url).map(|p| p.to_string_lossy().into_owned())
    }

    #[test]
    fn asset_path_directories_become_index() -> anyhow::Result<()> {
        assert_eq!(
            p("https://a.com/").as_deref(),
            Some("assets/a.com/index.html")
        );
        assert_eq!(
            p("https://a.com:8080/x/").as_deref(),
            Some("assets/a.com_8080/x/index.html")
        );
        Ok(())
    }

    #[test]
    fn asset_path_query_goes_before_extension() -> anyhow::Result<()> {
        let tag = hex8("v=1");
        assert_eq!(
            p("https://a.com/app.js?v=1"),
            Some(format!("assets/a.com/app~{tag}.js"))
        );
        assert_eq!(
            p("https://a.com/api?v=1"),
            Some(format!("assets/a.com/api~{tag}"))
        );
        Ok(())
    }

    #[test]
    fn asset_path_cannot_escape_host_dir() -> anyhow::Result<()> {
        for url in [
            "https://a.com/../../etc/passwd",
            "https://a.com/%2e%2e/%2e%2e/x",
            "https://a.com/a%2f..%2f..%2fb",
        ] {
            let path = asset_path(url).ok_or_else(|| anyhow::anyhow!("none for {url}"))?;
            assert!(path.starts_with("assets/a.com"), "{url} -> {path:?}");
            assert!(
                path.components().all(|c| matches!(c, Component::Normal(_))),
                "{url} -> {path:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn asset_path_shortens_long_segments() -> anyhow::Result<()> {
        let path = asset_path(&format!("https://a.com/{}", "x".repeat(300)))
            .ok_or_else(|| anyhow::anyhow!("none"))?;
        let name = path.file_name().map(|n| n.len()).unwrap_or(0);
        assert!(name <= 89 && name > 0, "{name}");
        Ok(())
    }

    #[test]
    fn asset_path_rejects_non_http() -> anyhow::Result<()> {
        assert_eq!(asset_path("data:text/plain,x"), None);
        Ok(())
    }

    #[test]
    fn asset_path_replaces_reserved_characters() -> anyhow::Result<()> {
        assert_eq!(
            p("https://a.com/a%3Ab%22c").as_deref(),
            Some("assets/a.com/a_b_c")
        );
        Ok(())
    }

    #[test]
    fn dedupe_case_renames_the_later_path() -> anyhow::Result<()> {
        let urls = vec![
            "https://a.com/A.js".to_string(),
            "https://a.com/a.js".to_string(),
        ];
        let mut paths = vec![
            PathBuf::from("assets/a.com/A.js"),
            PathBuf::from("assets/a.com/a.js"),
        ];
        dedupe_case(&mut paths, &urls);
        assert_eq!(paths[0], Path::new("assets/a.com/A.js"));
        assert_eq!(
            paths[1],
            PathBuf::from(format!("assets/a.com/a~{}.js", hex8(&urls[1])))
        );
        Ok(())
    }
}
