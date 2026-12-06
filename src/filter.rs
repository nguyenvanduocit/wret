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

/// Where a URL stands relative to the exploration scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// Same origin, passes `--include` (if any) and no `--exclude`.
    In,
    /// Another origin or a non-HTTP scheme: never explored, whatever the flags.
    OffOrigin,
    /// Same origin, rejected by `--include`/`--exclude` or the default deny list.
    Excluded,
}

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
        self.scope(url) == Scope::In
    }

    pub fn scope(&self, url: &Url) -> Scope {
        if !matches!(url.scheme(), "http" | "https") || url.origin() != self.origin {
            return Scope::OffOrigin;
        }
        let s = url.as_str();
        let included = self.includes.is_empty() || self.includes.iter().any(|r| r.is_match(s));
        if included && !self.excludes.iter().any(|r| r.is_match(s)) {
            Scope::In
        } else {
            Scope::Excluded
        }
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

    #[test]
    fn scope_separates_off_origin_from_excluded() -> Result<()> {
        let root = Url::parse("https://example.com/")?;
        let f = UrlFilter::new(&root, &["/docs".into()], &[], true)?;
        let scope = |u: &str| Url::parse(u).map(|u| f.scope(&u));
        assert_eq!(scope("https://example.com/docs/a")?, Scope::In);
        assert_eq!(scope("https://example.com/docs/login")?, Scope::Excluded);
        assert_eq!(scope("https://example.com/blog")?, Scope::Excluded);
        assert_eq!(scope("https://other.com/docs")?, Scope::OffOrigin);
        assert_eq!(scope("mailto:a@example.com")?, Scope::OffOrigin);
        Ok(())
    }

    #[test]
    fn default_deny_list_matches_paths_and_queries_not_prefixes() -> Result<()> {
        let root = Url::parse("https://example.com/")?;
        let f = UrlFilter::new(&root, &[], &[], true)?;
        let scope = |u: &str| Url::parse(u).map(|u| f.scope(&u));
        for denied in [
            "https://example.com/LOGIN",
            "https://example.com/logout?next=/",
            "https://example.com/wiki/Special:Random",
            "https://example.com/index.php?title=Special:Search",
            "https://example.com/index.php?title=Main&action=edit",
            "https://example.com/wp-admin/",
        ] {
            assert_eq!(scope(denied)?, Scope::Excluded, "{denied}");
        }
        for allowed in [
            "https://example.com/login-help",
            "https://example.com/index.php?title=Main&action=view",
            "https://example.com/wiki/Main_Page",
        ] {
            assert_eq!(scope(allowed)?, Scope::In, "{allowed}");
        }
        Ok(())
    }

    #[test]
    fn with_origin_moves_scope_and_keeps_rules() -> Result<()> {
        let root = Url::parse("https://www.example.com/")?;
        let f = UrlFilter::new(&root, &[], &["/private".into()], true)?
            .with_origin(&Url::parse("https://example.com/home")?);
        let scope = |u: &str| Url::parse(u).map(|u| f.scope(&u));
        assert_eq!(scope("https://example.com/docs")?, Scope::In);
        assert_eq!(scope("https://example.com/private/x")?, Scope::Excluded);
        assert_eq!(scope("https://example.com/login")?, Scope::Excluded);
        assert_eq!(scope("https://www.example.com/docs")?, Scope::OffOrigin);
        Ok(())
    }
}
