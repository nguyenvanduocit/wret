//! Which URLs the explorer may navigate to.

use anyhow::{Context, Result};
use regex::Regex;
use url::Url;

/// Pages that are almost never useful to explore and often have side effects
/// (auth flows, MediaWiki special pages, CMS admin endpoints).
const DEFAULT_EXCLUDES: &[&str] = &[
    r"/wiki/Special:",
    r"(?i)[?&]title=Special:",
    r"(?i)/login(/|$|\?)",
    r"(?i)/logout(/|$|\?)",
    r"(?i)/signin(/|$|\?)",
    r"(?i)/signup(/|$|\?)",
    r"(?i)/register(/|$|\?)",
    r"(?i)[?&]action=(edit|delete|history|raw|submit|purge|info|protect|unprotect|watch|unwatch|rollback)",
    r"(?i)[?&]do=(login|register|logout)",
    r"(?i)/wp-login\.php",
    r"(?i)/wp-admin(/|$)",
];

/// Decides whether a page URL is inside the exploration scope.
#[derive(Debug, Clone)]
pub struct UrlFilter {
    origin: url::Origin,
    includes: Vec<Regex>,
    excludes: Vec<Regex>,
}

impl UrlFilter {
    pub fn new(
        root: &Url,
        includes: &[String],
        excludes: &[String],
        default_excludes: bool,
    ) -> Result<Self> {
        let compile = |p: &str| Regex::new(p).with_context(|| format!("invalid regex {p:?}"));
        let mut exclude_patterns: Vec<Regex> =
            excludes.iter().map(|p| compile(p)).collect::<Result<_>>()?;
        if default_excludes {
            for p in DEFAULT_EXCLUDES {
                exclude_patterns.push(compile(p)?);
            }
        }
        Ok(Self {
            origin: root.origin(),
            includes: includes.iter().map(|p| compile(p)).collect::<Result<_>>()?,
            excludes: exclude_patterns,
        })
    }

    /// The same rules, scoped to the origin of `url` (used when the start page
    /// redirects to another origin, e.g. `www.example.com` -> `example.com`).
    pub fn with_origin(&self, url: &Url) -> Self {
        Self {
            origin: url.origin(),
            ..self.clone()
        }
    }

    /// Same origin as the root, passes `--include` (if any) and no `--exclude`.
    pub fn allows(&self, url: &Url) -> bool {
        if !matches!(url.scheme(), "http" | "https") || url.origin() != self.origin {
            return false;
        }
        let s = url.as_str();
        if !self.includes.is_empty() && !self.includes.iter().any(|r| r.is_match(s)) {
            return false;
        }
        !self.excludes.iter().any(|r| r.is_match(s))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_rules() -> Result<()> {
        let root = Url::parse("https://example.com/")?;
        let f = UrlFilter::new(&root, &[], &["/private".into()], true)?;
        assert!(f.allows(&Url::parse("https://example.com/docs?a=1")?));
        assert!(!f.allows(&Url::parse("https://other.com/docs")?));
        assert!(
            !f.allows(&Url::parse("http://example.com/docs")?),
            "origin includes scheme"
        );
        assert!(!f.allows(&Url::parse("https://example.com/login")?));
        assert!(!f.allows(&Url::parse("https://example.com/private/x")?));
        let open = UrlFilter::new(&root, &["/docs".into()], &[], false)?;
        assert!(open.allows(&Url::parse("https://example.com/docs/login")?));
        assert!(!open.allows(&Url::parse("https://example.com/blog")?));
        Ok(())
    }
}
