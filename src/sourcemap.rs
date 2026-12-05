//! Source maps: find a script's or stylesheet's map and unpack the original
//! sources it embeds. Pure: callers fetch and write.

use std::path::PathBuf;

use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use percent_encoding::percent_decode;
use serde::Deserialize;
use url::Url;

/// URL of the source map of an asset: the `SourceMap` / `X-SourceMap` response
/// header first, else the last `//# sourceMappingURL=` or
/// `/*# sourceMappingURL= */` comment in the body. Resolved against
/// `asset_url`; `data:` URLs are returned as they are.
pub fn map_url(asset_url: &str, headers: &[(String, String)], body: &[u8]) -> Option<String> {
    let header = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("sourcemap") || k.eq_ignore_ascii_case("x-sourcemap"))
        .map(|(_, v)| v.trim().to_string());
    let raw = header.or_else(|| last_comment(body))?;
    if raw.starts_with("data:") {
        return Some(raw);
    }
    Some(Url::parse(asset_url).ok()?.join(&raw).ok()?.to_string())
}

/// Value of the last `//# sourceMappingURL=` / `/*# sourceMappingURL= */`.
fn last_comment(body: &[u8]) -> Option<String> {
    const KEY: &[u8] = b"# sourceMappingURL=";
    let at = (0..body.len().saturating_sub(KEY.len() + 1))
        .rev()
        .find(|&i| body[i + 2..].starts_with(KEY) && matches!(&body[i..i + 2], b"//" | b"/*"))?;
    let rest = &body[at + 2 + KEY.len()..];
    let end = rest
        .iter()
        .position(|b| b.is_ascii_whitespace())
        .unwrap_or(rest.len());
    let value = String::from_utf8_lossy(&rest[..end]);
    let value = value.strip_suffix("*/").unwrap_or(&value);
    (!value.is_empty()).then(|| value.to_string())
}

/// Bytes of a `data:` URL (base64 or percent-encoded); `None` for anything else.
pub fn decode_data_url(url: &str) -> Option<Vec<u8>> {
    let (meta, data) = url.strip_prefix("data:")?.split_once(',')?;
    if meta.ends_with(";base64") {
        BASE64_STANDARD.decode(data.trim()).ok()
    } else {
        Some(percent_decode(data.as_bytes()).collect())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawMap {
    #[serde(default)]
    source_root: Option<String>,
    #[serde(default)]
    sources: Vec<Option<String>>,
    #[serde(default)]
    sources_content: Vec<Option<String>>,
}

/// Original sources embedded in a source map: `sources[i]` with
/// `sourcesContent[i]`, entries without content skipped. The path has its
/// scheme (`webpack://`, `file://`) stripped and `sourceRoot` applied, and keeps
/// no `.`, `..` or empty segment, so it stays inside wherever it is joined.
pub fn unpack(map: &[u8]) -> Vec<(PathBuf, String)> {
    let Ok(map) = serde_json::from_slice::<RawMap>(map) else {
        return Vec::new();
    };
    let root = map.source_root.unwrap_or_default();
    map.sources
        .into_iter()
        .zip(map.sources_content)
        .filter_map(|(source, content)| {
            let path = source_path(&root, &source?);
            (path.components().next().is_some()).then_some((path, content?))
        })
        .collect()
}

/// `sourceRoot` + source with any scheme stripped, minus `.`, `..` and empty segments.
fn source_path(root: &str, source: &str) -> PathBuf {
    let joined = if source.contains("://") || root.is_empty() {
        source.to_string()
    } else {
        format!("{root}/{source}")
    };
    let joined = joined
        .split_once("://")
        .map_or(joined.as_str(), |(_, rest)| rest);
    joined
        .split('/')
        .filter(|s| !matches!(*s, "" | "." | ".."))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(name: &str, value: &str) -> Vec<(String, String)> {
        vec![(name.into(), value.into())]
    }

    #[test]
    fn header_beats_comment() -> anyhow::Result<()> {
        let body = b"x();\n//# sourceMappingURL=from-comment.js.map\n";
        let got = map_url(
            "https://a.test/js/app.js",
            &h("SourceMap", "from-header.map"),
            body,
        );
        anyhow::ensure!(
            got.as_deref() == Some("https://a.test/js/from-header.map"),
            "{got:?}"
        );
        let got = map_url(
            "https://a.test/js/app.js",
            &h("x-sourcemap", "/m.map"),
            body,
        );
        anyhow::ensure!(got.as_deref() == Some("https://a.test/m.map"), "{got:?}");
        Ok(())
    }

    #[test]
    fn last_comment_wins() -> anyhow::Result<()> {
        let body = b"//# sourceMappingURL=first.map\nx();\n//# sourceMappingURL=last.map\n";
        let got = map_url("https://a.test/app.js", &[], body);
        anyhow::ensure!(got.as_deref() == Some("https://a.test/last.map"), "{got:?}");
        let css = b"a{}\n/*# sourceMappingURL=style.css.map */\n";
        let got = map_url("https://a.test/css/style.css", &[], css);
        anyhow::ensure!(
            got.as_deref() == Some("https://a.test/css/style.css.map"),
            "{got:?}"
        );
        let tight = b"a{}/*# sourceMappingURL=s.map*/";
        let got = map_url("https://a.test/s.css", &[], tight);
        anyhow::ensure!(got.as_deref() == Some("https://a.test/s.map"), "{got:?}");
        anyhow::ensure!(map_url("https://a.test/app.js", &[], b"x();").is_none());
        Ok(())
    }

    #[test]
    fn relative_url_resolved_and_data_kept() -> anyhow::Result<()> {
        let got = map_url(
            "https://a.test/js/app.js?v=1",
            &[],
            b"//# sourceMappingURL=../maps/app.js.map",
        );
        anyhow::ensure!(
            got.as_deref() == Some("https://a.test/maps/app.js.map"),
            "{got:?}"
        );
        let data = "data:application/json;base64,e30=";
        let body = format!("x();\n//# sourceMappingURL={data}\n");
        let got = map_url("https://a.test/app.js", &[], body.as_bytes());
        anyhow::ensure!(got.as_deref() == Some(data), "{got:?}");
        Ok(())
    }

    #[test]
    fn unpack_strips_scheme_and_stays_inside() -> anyhow::Result<()> {
        let map = br#"{"version":3,"sources":["webpack://app/src/app.ts","../../x.ts","webpack:///./lib/./y.ts","gone.ts"],
            "sourcesContent":["A","X","Y",null]}"#;
        let got = unpack(map);
        let want = vec![
            (PathBuf::from("app/src/app.ts"), "A".to_string()),
            (PathBuf::from("x.ts"), "X".to_string()),
            (PathBuf::from("lib/y.ts"), "Y".to_string()),
        ];
        anyhow::ensure!(got == want, "{got:?}");
        Ok(())
    }

    #[test]
    fn unpack_applies_source_root() -> anyhow::Result<()> {
        let map = br#"{"sourceRoot":"src/","sources":["a.ts","file:///abs/b.ts"],"sourcesContent":["A","B"]}"#;
        let got = unpack(map);
        let want = vec![
            (PathBuf::from("src/a.ts"), "A".to_string()),
            (PathBuf::from("abs/b.ts"), "B".to_string()),
        ];
        anyhow::ensure!(got == want, "{got:?}");
        anyhow::ensure!(unpack(b"not json").is_empty());
        Ok(())
    }

    #[test]
    fn decode_data_url_base64_map() -> anyhow::Result<()> {
        // {"sources":["a.ts"],"sourcesContent":["A"]}
        let url = "data:application/json;charset=utf-8;base64,eyJzb3VyY2VzIjpbImEudHMiXSwic291cmNlc0NvbnRlbnQiOlsiQSJdfQ==";
        let map = decode_data_url(url).ok_or_else(|| anyhow::anyhow!("not decoded"))?;
        anyhow::ensure!(unpack(&map) == vec![(PathBuf::from("a.ts"), "A".to_string())]);
        anyhow::ensure!(
            decode_data_url("data:application/json,%7B%7D").as_deref() == Some(&b"{}"[..])
        );
        anyhow::ensure!(decode_data_url("https://a.test/x.map").is_none());
        Ok(())
    }
}
