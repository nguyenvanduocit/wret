//! Form filling: which value goes into which field. Pure functions only; the
//! page lists its forms (`probe::forms`) and performs the fill (`probe::perform`).

use serde::Deserialize;

use crate::graph::{Action, Field};

/// A form found on the page, or a lone field outside any form.
#[derive(Debug, Clone, Deserialize)]
pub struct Form {
    /// CSS path of the `<form>`, or of the lone field.
    pub selector: String,
    /// Submit button text, or the form's or field's accessible name.
    pub label: String,
    /// `get` or `post` (a lone field counts as `get`).
    pub method: String,
    pub inputs: Vec<Input>,
}

/// One visible, editable field of a form.
#[derive(Debug, Clone, Deserialize)]
pub struct Input {
    pub selector: String,
    /// `name`, else `id`, else empty.
    pub name: String,
    /// `select`, `textarea`, or the input's `type` (`text`, `search`, `email`, `password`, ...).
    pub kind: String,
    /// Values of the enabled options of a `select`.
    #[serde(default)]
    pub options: Vec<String>,
    /// The value the field holds now.
    #[serde(default)]
    pub current: String,
    /// The `min` attribute, empty when absent.
    #[serde(default)]
    pub min: String,
}

impl Form {
    pub fn has_password(&self) -> bool {
        self.inputs.iter().any(|i| i.kind == "password")
    }

    /// The fill action for this form: every field that gets a value (see
    /// [`sample_value`]), then submit. `None` when no field gets one.
    pub fn action(self, overrides: &[(String, String)]) -> Option<Action> {
        let fields: Vec<Field> = self
            .inputs
            .iter()
            .filter_map(|i| {
                sample_value(i, overrides).map(|value| Field {
                    selector: i.selector.clone(),
                    name: i.name.clone(),
                    value,
                })
            })
            .collect();
        if fields.is_empty() {
            return None;
        }
        Some(Action::Fill {
            selector: self.selector,
            label: self.label,
            fields,
        })
    }
}

/// The value typed into `input`: the `--fill NAME=VALUE` override whose name
/// matches the field's `name` (or `id`), else a fixed sample per field type, so
/// capture and a later recapture type the same thing. Passwords get nothing;
/// a `select` gets its first option other than the current one.
pub fn sample_value(input: &Input, overrides: &[(String, String)]) -> Option<String> {
    if input.kind == "password" {
        return None;
    }
    if let Some((_, v)) = overrides
        .iter()
        .find(|(name, _)| !input.name.is_empty() && *name == input.name)
    {
        return Some(v.clone());
    }
    let value = match input.kind.as_str() {
        "select" => {
            return input
                .options
                .iter()
                .find(|o| !o.is_empty() && **o != input.current)
                .cloned();
        }
        "email" => "user@example.com",
        "number" | "range" if !input.min.is_empty() => input.min.as_str(),
        "number" | "range" => "1",
        "tel" => "5550100",
        "url" => "https://example.com/",
        "date" => "2024-01-01",
        "time" => "12:00",
        "datetime-local" => "2024-01-01T12:00",
        "month" => "2024-01",
        "week" => "2024-W01",
        "color" => "#336699",
        _ => "test",
    };
    Some(value.to_string())
}

/// Parses one `--fill NAME=VALUE` argument.
pub fn parse_override(arg: &str) -> Result<(String, String), String> {
    match arg.split_once('=') {
        Some((name, value)) if !name.is_empty() => Ok((name.to_string(), value.to_string())),
        _ => Err(format!("expected NAME=VALUE, got {arg:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(name: &str, kind: &str) -> Input {
        Input {
            selector: format!("#{name}"),
            name: name.into(),
            kind: kind.into(),
            options: vec![],
            current: String::new(),
            min: String::new(),
        }
    }

    #[test]
    fn sample_values_by_type_and_override() {
        let none: &[(String, String)] = &[];
        assert_eq!(
            sample_value(&input("q", "search"), none).as_deref(),
            Some("test")
        );
        assert_eq!(
            sample_value(&input("e", "email"), none).as_deref(),
            Some("user@example.com")
        );
        let mut n = input("n", "number");
        n.min = "5".into();
        assert_eq!(sample_value(&n, none).as_deref(), Some("5"));
        assert_eq!(sample_value(&input("p", "password"), none), None);
        let over = [("q".to_string(), "shoes".to_string())];
        assert_eq!(
            sample_value(&input("q", "text"), &over).as_deref(),
            Some("shoes")
        );
        assert_eq!(
            sample_value(&input("p", "password"), &[("p".into(), "x".into())]),
            None,
            "passwords are never typed"
        );
    }

    #[test]
    fn select_takes_first_other_option() {
        let mut s = input("sort", "select");
        s.options = vec![String::new(), "new".into(), "old".into()];
        s.current = "new".into();
        assert_eq!(sample_value(&s, &[]).as_deref(), Some("old"));
        s.options = vec!["new".into()];
        assert_eq!(sample_value(&s, &[]), None, "nothing to change");
    }

    #[test]
    fn form_without_values_has_no_action() {
        let form = Form {
            selector: "form".into(),
            label: "Log in".into(),
            method: "post".into(),
            inputs: vec![input("pw", "password")],
        };
        assert!(form.has_password());
        assert!(form.action(&[]).is_none());
    }

    #[test]
    fn parse_override_needs_a_name() {
        assert_eq!(parse_override("q=a=b"), Ok(("q".into(), "a=b".into())));
        assert!(parse_override("=x").is_err());
        assert!(parse_override("q").is_err());
    }
}
