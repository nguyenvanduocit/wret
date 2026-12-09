//! Page-level operations shared by capture and verify: list possible actions,
//! perform one, observe the resulting state.

use std::time::Duration;

use anyhow::{Result, bail};
use serde::Deserialize;

use crate::browser::Session;
use crate::fill::Form;
use crate::graph::{Action, fingerprint};

/// How long to wait for the page to go quiet after each action.
#[derive(Debug, Clone, Copy)]
pub struct Settle {
    pub quiet: Duration,
    pub max: Duration,
}

impl Default for Settle {
    fn default() -> Self {
        Settle {
            quiet: Duration::from_millis(500),
            max: Duration::from_secs(10),
        }
    }
}

/// What the page shows right now.
#[derive(Debug, Clone, Deserialize)]
pub struct Observation {
    pub url: String,
    pub title: String,
    #[serde(skip)]
    pub fingerprint: String,
    pub text: String,
    /// `document.documentElement.outerHTML`.
    pub dom: String,
}

/// A candidate action found on the page, before scope filtering.
#[derive(Debug, Clone, Deserialize)]
pub struct Candidate {
    pub kind: String,
    pub url: String,
    pub selector: String,
    pub label: String,
}

impl Candidate {
    /// A link that leads to another document (`url` is its target).
    pub fn is_link(&self) -> bool {
        self.kind == "navigate"
    }

    pub fn click(self) -> Action {
        Action::Click {
            selector: self.selector,
            label: self.label,
        }
    }

    pub fn navigate(self) -> Action {
        Action::Navigate { url: self.url }
    }
}

const OBSERVE_JS: &str = r#"({
  url: location.href,
  title: document.title,
  text: document.body ? document.body.innerText : "",
  dom: document.documentElement.outerHTML
})"#;

/// `path(el)`: a CSS path that finds `el`; `visible(el)`: it takes up space on screen.
const DOM_HELPERS_JS: &str = r#"
  const unique = (s) => document.querySelectorAll(s).length === 1;
  const path = (el) => {
    const parts = [];
    for (let e = el; e && e.nodeType === 1 && e !== document.documentElement; e = e.parentElement) {
      if (e.id && unique('#' + CSS.escape(e.id))) { parts.unshift('#' + CSS.escape(e.id)); break; }
      let i = 1;
      for (let s = e.previousElementSibling; s; s = s.previousElementSibling) if (s.tagName === e.tagName) i++;
      parts.unshift(e.tagName.toLowerCase() + ':nth-of-type(' + i + ')');
    }
    return parts.join(' > ');
  };
  const visible = (el) => {
    const r = el.getBoundingClientRect();
    return r.width > 0 && r.height > 0 && getComputedStyle(el).visibility !== 'hidden';
  };
  const text = (s) => (s || '').trim().replace(/\s+/g, ' ').slice(0, 80);
"#;

/// Visible interactive elements with a CSS path to click them by. Links that
/// leave the current document are `navigate` candidates and carry their target.
const CANDIDATES_JS: &str = r#"
  const here = location.href.split('#')[0];
  const out = [];
  const q = 'a[href], button, summary, [role=button], [role=tab], [role=menuitem], [role=link], input[type=button], input[type=submit], [onclick]';
  for (const el of document.querySelectorAll(q)) {
    if (!visible(el) || el.disabled) continue;
    const label = text(el.innerText || el.value || el.getAttribute('aria-label') || el.title);
    const href = el.tagName === 'A' ? el.href : '';
    const target = href.split('#')[0];
    const leaves = /^https?:/.test(href) && !(target === here && href.includes('#'));
    out.push(leaves
      ? { kind: 'navigate', url: target, selector: path(el), label }
      : { kind: 'click', url: '', selector: path(el), label });
  }
  return out;
"#;

/// Forms with their visible, editable fields, plus each such field that sits
/// outside any form (a live search box, a filter) as a form of its own.
const FORMS_JS: &str = r#"
  const skip = ['hidden', 'submit', 'button', 'reset', 'image', 'file', 'checkbox', 'radio'];
  const editable = (el) => visible(el) && !el.disabled && !el.readOnly
    && (el.tagName !== 'INPUT' || !skip.includes(el.type));
  const name = (el) => text(el.getAttribute('aria-label') || el.placeholder || el.name || el.id);
  const input = (el) => ({
    selector: path(el),
    name: el.name || el.id || '',
    kind: el.tagName === 'SELECT' ? 'select' : el.tagName === 'TEXTAREA' ? 'textarea' : el.type,
    options: el.tagName === 'SELECT' ? [...el.options].filter(o => !o.disabled).map(o => o.value) : [],
    current: el.value || '',
    min: el.getAttribute('min') || '',
  });
  const out = [];
  for (const form of document.forms) {
    const inputs = [...form.elements].filter(e => /^(INPUT|TEXTAREA|SELECT)$/.test(e.tagName) && editable(e));
    if (!inputs.length) continue;
    const submit = form.querySelector('button:not([type=button]):not([type=reset]), input[type=submit]');
    const label = text((submit && (submit.innerText || submit.value)) || form.getAttribute('aria-label')
      || form.name || form.id || name(inputs[0]));
    out.push({ selector: path(form), label, method: form.method, inputs: inputs.map(input) });
  }
  for (const el of document.querySelectorAll('input, textarea, select')) {
    if (el.form || !editable(el)) continue;
    out.push({ selector: path(el), label: name(el), method: 'get', inputs: [input(el)] });
  }
  return out;
"#;

/// Sets each field the way typing would (the native value setter, so React and
/// Vue see the change, then `input` and `change` events), then submits: a form
/// through `requestSubmit()` (its submit handlers and validation run), a lone
/// field with an Enter key press. Returns an error text, empty on success.
const FILL_JS: &str = r#"
  const root = document.querySelector(ROOT);
  if (!root) return 'element ' + ROOT + ' not found';
  for (const f of FIELDS) {
    const el = document.querySelector(f.selector);
    if (!el) return 'field ' + f.selector + ' not found';
    el.focus();
    const proto = el.tagName === 'SELECT' ? HTMLSelectElement.prototype
      : el.tagName === 'TEXTAREA' ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
    Object.getOwnPropertyDescriptor(proto, 'value').set.call(el, f.value);
    el.dispatchEvent(new Event('input', { bubbles: true }));
    el.dispatchEvent(new Event('change', { bubbles: true }));
  }
  if (root.tagName === 'FORM') {
    if (!root.checkValidity()) return 'form ' + ROOT + ' does not validate';
    root.requestSubmit();
  } else {
    for (const type of ['keydown', 'keypress', 'keyup']) {
      root.dispatchEvent(new KeyboardEvent(type, { key: 'Enter', code: 'Enter', keyCode: 13, which: 13, bubbles: true }));
    }
  }
  return '';
"#;

/// Wraps a script body that uses [`DOM_HELPERS_JS`] into an expression.
fn with_helpers(body: &str) -> String {
    format!("(() => {{{DOM_HELPERS_JS}{body}}})()")
}

pub async fn observe(session: &Session) -> Result<Observation> {
    let mut obs: Observation = session.eval(OBSERVE_JS).await?;
    obs.fingerprint = fingerprint(&obs.title, &obs.text);
    Ok(obs)
}

pub async fn candidates(session: &Session) -> Result<Vec<Candidate>> {
    session.eval(&with_helpers(CANDIDATES_JS)).await
}

pub async fn forms(session: &Session) -> Result<Vec<Form>> {
    session.eval(&with_helpers(FORMS_JS)).await
}

/// Performs one action and waits for the page to settle. A `Navigate` stands
/// for opening the URL in a fresh tab: cookies and storage of `clean_origins`
/// are deleted first, so the result does not depend on earlier actions.
/// Returns the URLs still loading when a settle timed out.
pub async fn perform(
    session: &Session,
    action: &Action,
    settle: Settle,
    clean_origins: &[String],
) -> Result<Vec<String>> {
    let mut slow = Vec::new();
    perform_collecting(session, action, settle, clean_origins, &mut slow).await?;
    Ok(slow)
}

/// Like [`perform`], but adds slow URLs to `slow` as they are found, so the
/// ones seen before an error are kept.
pub async fn perform_collecting(
    session: &Session,
    action: &Action,
    settle: Settle,
    clean_origins: &[String],
    slow: &mut Vec<String>,
) -> Result<()> {
    match action {
        Action::Navigate { url } => {
            session.clear_site_data(clean_origins).await?;
            session.goto(url).await?
        }
        Action::Click { selector, .. } => {
            let js = format!(
                "(() => {{ const el = document.querySelector({}); if (!el) return false; el.click(); return true; }})()",
                serde_json::to_string(selector)?
            );
            let clicked: bool = session.eval(&js).await?;
            if !clicked {
                bail!("element {selector:?} not found");
            }
        }
        Action::Fill {
            selector, fields, ..
        } => {
            let js = format!(
                "(() => {{ const ROOT = {}; const FIELDS = {};{FILL_JS}}})()",
                serde_json::to_string(selector)?,
                serde_json::to_string(fields)?
            );
            let error: String = session.eval(&js).await?;
            if !error.is_empty() {
                bail!("{error}");
            }
        }
    }
    slow.extend(session.settle(settle.quiet, settle.max).await);
    scroll_through(session, settle, slow).await
}

/// Scroll steps before giving up on reaching the bottom (infinite feeds never end).
const MAX_SCROLL_STEPS: usize = 20;

const SCROLL_STEP_JS: &str = "(() => { window.scrollBy(0, window.innerHeight); \
    return window.scrollY + window.innerHeight >= document.documentElement.scrollHeight - 2; })()";

/// Scrolls to the bottom one screen at a time, then back to the top, so content
/// that loads when it scrolls into view (lazy images, infinite lists) is loaded
/// — the same way in capture and in verify.
async fn scroll_through(session: &Session, settle: Settle, slow: &mut Vec<String>) -> Result<()> {
    for _ in 0..MAX_SCROLL_STEPS {
        let at_bottom: bool = session.eval(SCROLL_STEP_JS).await?;
        tokio::time::sleep(Duration::from_millis(100)).await;
        if at_bottom {
            break;
        }
    }
    slow.extend(session.settle(settle.quiet, settle.max).await);
    let _: bool = session
        .eval("(() => { window.scrollTo(0, 0); return true; })()")
        .await?;
    Ok(())
}
