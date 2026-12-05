//! Quick questions about an archive without a full export.
//!
//! Pure answers over the archive; the CLI prints them, the MCP server will
//! return the same structs.

use anyhow::{Context, Result};
use serde::Serialize;

use crate::archive::{ArchiveDir, Exchange, normalize_url};
use crate::export::{self, ApiEntry, Gap, Index, ScreenEntry};

fn load_index(dir: &ArchiveDir) -> Result<Index> {
    let (archive, graph) = dir.load()?;
    Ok(export::index(&archive, &graph))
}

pub fn screens(dir: &ArchiveDir) -> Result<Vec<ScreenEntry>> {
    Ok(load_index(dir)?.screens)
}

pub fn apis(dir: &ArchiveDir) -> Result<Vec<ApiEntry>> {
    Ok(load_index(dir)?.apis)
}

pub fn gaps(dir: &ArchiveDir) -> Result<Vec<Gap>> {
    Ok(load_index(dir)?.gaps)
}

#[derive(Debug, Serialize)]
pub struct Body {
    pub url: String,
    pub status: i64,
    pub content_type: Option<String>,
    /// The body as text, cut to `max_bytes`; `None` for binary bodies.
    pub text: Option<String>,
    pub truncated: bool,
    /// Where a binary body sits in a `wret export` folder.
    pub binary_path: Option<String>,
}

fn content_type(ex: &Exchange) -> Option<String> {
    ex.headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        .map(|(_, v)| v.clone())
}

/// Decodes at most `max_bytes` of `bytes` as text, cutting on a char boundary.
/// `None` when the bytes are not UTF-8.
fn text_prefix(bytes: &[u8], max_bytes: usize) -> Option<&str> {
    let cut = bytes.len() > max_bytes;
    let head = &bytes[..bytes.len().min(max_bytes)];
    match std::str::from_utf8(head) {
        Ok(s) => Some(s),
        // A char split by the cut is not binary; stop before it.
        Err(e) if cut && e.error_len().is_none() => {
            std::str::from_utf8(&head[..e.valid_up_to()]).ok()
        }
        Err(_) => None,
    }
}

pub fn read_body(dir: &ArchiveDir, url: &str, max_bytes: usize) -> Result<Body> {
    let (archive, _) = dir.load()?;
    let wanted = normalize_url(url);
    let ex = archive
        .exchanges
        .iter()
        .find(|e| normalize_url(&e.url) == wanted)
        .with_context(|| format!("no recorded exchange for {url}"))?;
    let bytes = match &ex.body {
        Some(hash) => dir.body(hash)?,
        None => Vec::new(),
    };
    let text = text_prefix(&bytes, max_bytes).map(str::to_owned);
    let binary_path = match text {
        Some(_) => None,
        None => export::asset_path(&ex.url).map(|p| p.to_string_lossy().into_owned()),
    };
    Ok(Body {
        url: ex.url.clone(),
        status: ex.status,
        content_type: content_type(ex),
        truncated: text.as_ref().is_some_and(|t| t.len() < bytes.len()),
        text,
        binary_path,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::{Archive, FORMAT};
    use crate::graph::Graph;

    fn ex(url: &str, headers: Vec<(String, String)>, hash: String) -> Exchange {
        Exchange {
            method: "GET".into(),
            url: url.into(),
            resource_type: "Fetch".into(),
            variant: None,
            request_body: None,
            request_headers: vec![],
            status: 200,
            headers,
            body: Some(hash),
        }
    }

    fn archive_with(name: &str, bodies: &[(&str, &str, &[u8])]) -> Result<ArchiveDir> {
        let root = std::env::temp_dir().join(format!("wret-inspect-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = ArchiveDir::create(&root)?;
        let mut exchanges = Vec::new();
        for (url, ctype, bytes) in bodies {
            let hash = dir.put_body(bytes)?;
            let headers = vec![("Content-Type".to_string(), (*ctype).to_string())];
            exchanges.push(ex(url, headers, hash));
        }
        let archive = Archive {
            format: FORMAT,
            root_url: "https://a.com/".into(),
            clock_ms: None,
            exchanges,
            report: None,
        };
        dir.save(&archive, &Graph::default())?;
        Ok(dir)
    }

    #[test]
    fn read_body_truncates_and_skips_binary() -> Result<()> {
        let big = "a".repeat(100 * 1024);
        let png = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0xff, 0xfe];
        let dir = archive_with(
            "body",
            &[
                ("https://a.com/big.txt", "text/plain", big.as_bytes()),
                ("https://a.com/logo.png", "image/png", &png),
            ],
        )?;

        let b = read_body(&dir, "https://a.com/big.txt", 32768)?;
        assert_eq!(b.text.as_deref().map(str::len), Some(32768));
        assert!(b.truncated);
        assert_eq!(b.content_type.as_deref(), Some("text/plain"));
        assert_eq!(b.binary_path, None);

        let b = read_body(&dir, "https://a.com/logo.png", 32768)?;
        assert_eq!(b.text, None);
        assert!(b.binary_path.is_some_and(|p| p.ends_with(".png")));

        assert!(read_body(&dir, "https://a.com/nope", 32768).is_err());
        Ok(())
    }

    #[test]
    fn read_body_cuts_on_char_boundary() -> Result<()> {
        let dir = archive_with(
            "utf8",
            &[("https://a.com/t", "text/plain", "ééé".as_bytes())],
        )?;
        let b = read_body(&dir, "https://a.com/t", 3)?;
        assert_eq!(b.text.as_deref(), Some("é"));
        assert!(b.truncated);
        let b = read_body(&dir, "https://a.com/t", 6)?;
        assert_eq!(b.text.as_deref(), Some("ééé"));
        assert!(!b.truncated);
        Ok(())
    }
}
