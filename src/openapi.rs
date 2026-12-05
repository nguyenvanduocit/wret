//! OpenAPI 3.1 document inferred from recorded API (XHR/fetch) traffic. Pure: no I/O.
//!
//! - One `servers` entry per origin. With several origins each path item also
//!   lists the origins it was seen on.
//! - Path segments that look like ids become `{id}`, `{id2}`, ... (see [`looks_like_id`]).
//! - Query parameters: union of names; `required` when present in every call.
//! - Request and response bodies that parse as JSON get a schema merged across
//!   all samples plus one (truncated) example; other bodies only name their media type.
//! - Methods OpenAPI 3.1 cannot express (anything outside get/put/post/delete/
//!   options/head/patch/trace) are left out.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};
use url::Url;

use crate::archive::Exchange;

const METHODS: [&str; 8] = [
    "get", "put", "post", "delete", "options", "head", "patch", "trace",
];
const EXAMPLE_ITEMS: usize = 3;
const EXAMPLE_CHARS: usize = 200;

/// Builds the OpenAPI document. `body` resolves a body hash to its bytes; `None`
/// (unknown hash) counts as a body whose content is not known.
pub fn build_spec(exchanges: &[Exchange], body: impl Fn(&str) -> Option<Vec<u8>>) -> Value {
    let mut ops: BTreeMap<(String, String), Operation> = BTreeMap::new();
    let mut origins: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for ex in exchanges
        .iter()
        .filter(|e| matches!(e.resource_type.as_str(), "Xhr" | "Fetch"))
    {
        let method = ex.method.to_ascii_lowercase();
        let Ok(url) = Url::parse(&ex.url) else {
            continue;
        };
        if !METHODS.contains(&method.as_str()) || !url.origin().is_tuple() {
            continue;
        }
        let (path, ids) = template_path(url.path());
        origins
            .entry(path.clone())
            .or_default()
            .insert(url.origin().ascii_serialization());
        ops.entry((path, method))
            .or_default()
            .record(ex, &url, &ids, &body);
    }

    let all_origins: BTreeSet<&String> = origins.values().flatten().collect();
    let mut paths = Map::new();
    let mut used_ids = BTreeSet::new();
    for ((path, method), op) in &ops {
        let id = unique(operation_id(method, path), &mut used_ids);
        let item = paths
            .entry(path.clone())
            .or_insert_with(|| path_item(origins.get(path), all_origins.len() > 1));
        if let Value::Object(item) = item {
            item.insert(method.clone(), op.to_json(method, path, id));
        }
    }
    json!({
        "openapi": "3.1.0",
        "info": {
            "title": "Recorded API",
            "version": "0.0.0",
            "description": "Inferred by wret from XHR/fetch traffic recorded during capture.",
        },
        "servers": all_origins.iter().map(|o| json!({"url": o})).collect::<Vec<_>>(),
        "paths": paths,
    })
}

fn path_item(origins: Option<&BTreeSet<String>>, per_path_servers: bool) -> Value {
    let mut item = Map::new();
    if per_path_servers {
        let servers: Vec<Value> = origins
            .into_iter()
            .flatten()
            .map(|o| json!({"url": o}))
            .collect();
        item.insert("servers".into(), Value::Array(servers));
    }
    Value::Object(item)
}

/// Replaces id-like segments with `{id}`, `{id2}`, ... Returns the template and
/// the replaced values in order.
pub(crate) fn template_path(path: &str) -> (String, Vec<String>) {
    let mut ids = Vec::new();
    let segments: Vec<String> = path
        .split('/')
        .map(|seg| {
            if looks_like_id(seg) {
                ids.push(seg.to_string());
                format!("{{{}}}", param_name(ids.len()))
            } else {
                seg.to_string()
            }
        })
        .collect();
    (segments.join("/"), ids)
}

fn param_name(position: usize) -> String {
    if position == 1 {
        "id".into()
    } else {
        format!("id{position}")
    }
}

/// An id: all digits, a UUID, or a token of 16+ `[A-Za-z0-9_-]` characters
/// with letters and digits where every `-`/`_`-separated part holds a digit
/// (so slugs like `best-laptops-2024-review` stay literal).
fn looks_like_id(seg: &str) -> bool {
    let token = seg.len() >= 16
        && seg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        && seg.chars().any(|c| c.is_ascii_alphabetic())
        && seg
            .split(['-', '_'])
            .all(|part| part.chars().any(|c| c.is_ascii_digit()));
    (!seg.is_empty() && seg.chars().all(|c| c.is_ascii_digit())) || is_uuid(seg) || token
}

fn is_uuid(seg: &str) -> bool {
    let parts: Vec<&str> = seg.split('-').collect();
    parts.iter().map(|p| p.len()).eq([8, 4, 4, 4, 12])
        && parts
            .iter()
            .all(|p| p.chars().all(|c| c.is_ascii_hexdigit()))
}

/// `get /api/items/{id}` → `getApiItemsId`.
fn operation_id(method: &str, path: &str) -> String {
    let words = path
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty());
    let mut id = method.to_string();
    for word in words {
        let mut chars = word.chars();
        if let Some(first) = chars.next() {
            id.push(first.to_ascii_uppercase());
            id.extend(chars);
        }
    }
    id
}

fn unique(base: String, used: &mut BTreeSet<String>) -> String {
    let mut id = base.clone();
    let mut n = 2;
    while !used.insert(id.clone()) {
        id = format!("{base}{n}");
        n += 1;
    }
    id
}

/// Everything recorded for one method on one path template.
#[derive(Default)]
struct Operation {
    calls: usize,
    path_params: Vec<Shape>,
    query: BTreeMap<String, Param>,
    calls_with_body: usize,
    request: BTreeMap<String, Media>,
    /// Status key → media type → samples. An empty map is a bodiless response.
    responses: BTreeMap<String, BTreeMap<String, Media>>,
}

#[derive(Default)]
struct Param {
    calls: usize,
    shape: Shape,
}

#[derive(Default)]
struct Media {
    /// `None` when no sample parsed as JSON.
    shape: Option<Shape>,
    example: Option<Value>,
}

impl Operation {
    fn record(
        &mut self,
        ex: &Exchange,
        url: &Url,
        ids: &[String],
        body: &impl Fn(&str) -> Option<Vec<u8>>,
    ) {
        self.calls += 1;
        if self.path_params.len() < ids.len() {
            self.path_params.resize_with(ids.len(), Shape::default);
        }
        for (shape, value) in self.path_params.iter_mut().zip(ids) {
            shape.add(&scalar(value));
        }
        let mut seen = BTreeSet::new();
        for (name, value) in url.query_pairs() {
            let param = self.query.entry(name.to_string()).or_default();
            if seen.insert(name.to_string()) {
                param.calls += 1;
            }
            param.shape.add(&scalar(&value));
        }
        if let Some(hash) = &ex.request_body {
            self.calls_with_body += 1;
            add_body(&mut self.request, None, body(hash).as_deref());
        }
        let media = self.responses.entry(status_key(ex.status)).or_default();
        if let Some(hash) = &ex.body {
            add_body(
                media,
                content_type(&ex.headers).as_deref(),
                body(hash).as_deref(),
            );
        }
    }

    fn to_json(&self, method: &str, path: &str, operation_id: String) -> Value {
        let path_params = path_param_names(path).into_iter().enumerate().map(|(i, name)| {
            let schema = self.path_params.get(i).map(Shape::to_schema);
            json!({"name": name, "in": "path", "required": true, "schema": schema.unwrap_or_else(|| json!({}))})
        });
        let query_params = self.query.iter().map(|(name, p)| {
            json!({"name": name, "in": "query", "required": p.calls == self.calls, "schema": p.shape.to_schema()})
        });
        let parameters: Vec<Value> = path_params.chain(query_params).collect();
        let responses: Map<String, Value> = self
            .responses
            .iter()
            .map(|(status, media)| {
                let mut response = Map::new();
                response.insert(
                    "description".into(),
                    json!(format!("Recorded {status} response")),
                );
                if !media.is_empty() {
                    response.insert("content".into(), content(media));
                }
                (status.clone(), Value::Object(response))
            })
            .collect();

        let mut op = Map::new();
        op.insert(
            "summary".into(),
            json!(format!("{} {path}", method.to_ascii_uppercase())),
        );
        op.insert("operationId".into(), json!(operation_id));
        if !parameters.is_empty() {
            op.insert("parameters".into(), Value::Array(parameters));
        }
        if self.calls_with_body > 0 {
            op.insert(
                "requestBody".into(),
                json!({"required": self.calls_with_body == self.calls, "content": content(&self.request)}),
            );
        }
        op.insert("responses".into(), Value::Object(responses));
        Value::Object(op)
    }
}

fn path_param_names(path: &str) -> Vec<&str> {
    path.split('/')
        .filter_map(|seg| seg.strip_prefix('{')?.strip_suffix('}'))
        .collect()
}

fn content(media: &BTreeMap<String, Media>) -> Value {
    let content: Map<String, Value> = media
        .iter()
        .map(|(media_type, m)| {
            let mut obj = Map::new();
            if let Some(shape) = &m.shape {
                obj.insert("schema".into(), shape.to_schema());
            }
            if let Some(example) = &m.example {
                obj.insert("example".into(), example.clone());
            }
            (media_type.clone(), Value::Object(obj))
        })
        .collect();
    Value::Object(content)
}

/// Adds one body sample. A body that parses as JSON keeps its declared media
/// type (servers often send JSON as text/plain) or gets `application/json`.
fn add_body(media: &mut BTreeMap<String, Media>, declared: Option<&str>, bytes: Option<&[u8]>) {
    let json = bytes.and_then(|b| serde_json::from_slice::<Value>(b).ok());
    let fallback = if json.is_some() {
        "application/json"
    } else {
        "application/octet-stream"
    };
    let entry = media
        .entry(declared.unwrap_or(fallback).to_string())
        .or_default();
    if let Some(value) = json {
        entry.shape.get_or_insert_with(Shape::default).add(&value);
        entry.example.get_or_insert_with(|| truncate(&value));
    }
}

fn content_type(headers: &[(String, String)]) -> Option<String> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        .and_then(|(_, v)| v.split(';').next())
        .map(|ct| ct.trim().to_ascii_lowercase())
        .filter(|ct| !ct.is_empty())
}

fn status_key(status: i64) -> String {
    if (100..=599).contains(&status) {
        status.to_string()
    } else {
        "default".into()
    }
}

/// A query or path value read as the JSON scalar it spells.
fn scalar(raw: &str) -> Value {
    if let Ok(i) = raw.parse::<i64>() {
        json!(i)
    } else if let Some(n) = raw.parse::<f64>().ok().filter(|n| n.is_finite()) {
        json!(n)
    } else if let Ok(b) = raw.parse::<bool>() {
        json!(b)
    } else {
        json!(raw)
    }
}

/// Keeps examples small: arrays cut to a few items, long strings cut short.
fn truncate(value: &Value) -> Value {
    match value {
        Value::Array(items) => items.iter().take(EXAMPLE_ITEMS).map(truncate).collect(),
        Value::Object(map) => {
            Value::Object(map.iter().map(|(k, v)| (k.clone(), truncate(v))).collect())
        }
        Value::String(s) if s.chars().count() > EXAMPLE_CHARS => {
            json!(format!(
                "{}…",
                s.chars().take(EXAMPLE_CHARS).collect::<String>()
            ))
        }
        other => other.clone(),
    }
}

/// The union of every JSON kind seen at one position across samples.
#[derive(Debug, Default, Clone)]
struct Shape {
    null: bool,
    boolean: bool,
    integer: bool,
    number: bool,
    string: bool,
    /// Item shape of every array seen here (empty for `[]` only).
    array: Option<Box<Shape>>,
    object: Option<ObjectShape>,
}

#[derive(Debug, Default, Clone)]
struct ObjectShape {
    samples: usize,
    /// Property → (number of samples holding it, its shape).
    props: BTreeMap<String, (usize, Shape)>,
}

impl Shape {
    fn add(&mut self, value: &Value) {
        match value {
            Value::Null => self.null = true,
            Value::Bool(_) => self.boolean = true,
            Value::Number(n) if n.is_f64() => self.number = true,
            Value::Number(_) => self.integer = true,
            Value::String(_) => self.string = true,
            Value::Array(items) => {
                let shape = self.array.get_or_insert_with(Box::default);
                for item in items {
                    shape.add(item);
                }
            }
            Value::Object(map) => {
                let obj = self.object.get_or_insert_with(ObjectShape::default);
                obj.samples += 1;
                for (key, v) in map {
                    let (count, shape) = obj.props.entry(key.clone()).or_default();
                    *count += 1;
                    shape.add(v);
                }
            }
        }
    }

    /// One kind → its schema; only scalar kinds → `type: [...]`; else `anyOf`.
    fn to_schema(&self) -> Value {
        let scalars = [
            (self.null, "null"),
            (self.boolean, "boolean"),
            (self.integer && !self.number, "integer"),
            (self.number, "number"),
            (self.string, "string"),
        ];
        let types: Vec<&str> = scalars
            .iter()
            .filter(|(on, _)| *on)
            .map(|(_, t)| *t)
            .collect();
        let mut alts: Vec<Value> = types.iter().map(|t| json!({"type": t})).collect();
        if let Some(items) = &self.array {
            alts.push(json!({"type": "array", "items": items.to_schema()}));
        }
        if let Some(obj) = &self.object {
            alts.push(obj.to_schema());
        }
        match alts.len() {
            0 => json!({}),
            1 => alts.pop().unwrap_or_default(),
            n if n == types.len() => json!({"type": types}),
            _ => json!({"anyOf": alts}),
        }
    }
}

impl ObjectShape {
    fn to_schema(&self) -> Value {
        let properties: Map<String, Value> = self
            .props
            .iter()
            .map(|(k, (_, shape))| (k.clone(), shape.to_schema()))
            .collect();
        let required: Vec<&String> = self
            .props
            .iter()
            .filter(|(_, (count, _))| *count == self.samples)
            .map(|(k, _)| k)
            .collect();
        let mut schema = Map::new();
        schema.insert("type".into(), json!("object"));
        schema.insert("properties".into(), Value::Object(properties));
        if !required.is_empty() {
            schema.insert("required".into(), json!(required));
        }
        Value::Object(schema)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn id_segments_become_path_params() {
        let t = |p: &str| template_path(p).0;
        assert_eq!(t("/api/items/12"), "/api/items/{id}");
        assert_eq!(t("/api/items/57"), "/api/items/{id}");
        assert_eq!(
            t("/u/550e8400-e29b-41d4-a716-446655440000/posts/9f86d081884c7d65"),
            "/u/{id}/posts/{id2}"
        );
        assert_eq!(t("/s/aZ3_kfJ9-Qp2xYw8"), "/s/{id}");
        assert_eq!(
            t("/blog/best-laptops-2024-review"),
            "/blog/best-laptops-2024-review"
        );
        assert_eq!(t("/api/v2/users"), "/api/v2/users");
        assert_eq!(t("/"), "/");
    }

    #[test]
    fn schemas_merge_across_samples() {
        let mut shape = Shape::default();
        shape.add(&json!({"a": 1, "b": "x", "list": [1, "two"]}));
        shape.add(&json!({"a": 2.5, "c": null, "list": [{"k": true}]}));
        assert_eq!(
            shape.to_schema(),
            json!({
                "type": "object",
                "required": ["a", "list"],
                "properties": {
                    "a": {"type": "number"},
                    "b": {"type": "string"},
                    "c": {"type": "null"},
                    "list": {"type": "array", "items": {"anyOf": [
                        {"type": "integer"},
                        {"type": "string"},
                        {"type": "object", "required": ["k"], "properties": {"k": {"type": "boolean"}}},
                    ]}},
                },
            })
        );
        let mut scalar_mix = Shape::default();
        scalar_mix.add(&json!("x"));
        scalar_mix.add(&json!(null));
        assert_eq!(scalar_mix.to_schema(), json!({"type": ["null", "string"]}));
    }

    fn exchange(method: &str, url: &str, status: i64, body: Option<&str>) -> Exchange {
        Exchange {
            method: method.into(),
            url: url.into(),
            resource_type: "Fetch".into(),
            variant: None,
            request_body: None,
            request_headers: vec![],
            status,
            headers: vec![(
                "Content-Type".into(),
                "application/json; charset=utf-8".into(),
            )],
            body: body.map(Into::into),
        }
    }

    #[test]
    fn spec_from_recorded_traffic() -> anyhow::Result<()> {
        let mut doc = exchange("GET", "https://a.com/", 200, Some("html"));
        doc.resource_type = "Document".into();
        let mut post = exchange("POST", "https://a.com/api/items", 201, Some("item12"));
        post.request_body = Some("new".into());
        let mut missing = exchange("GET", "https://cdn.b.com/v1/x", 404, Some("nf"));
        missing.headers = vec![("content-type".into(), "text/html".into())];
        let exchanges = vec![
            doc,
            exchange(
                "GET",
                "https://a.com/api/items/12?page=1&full=true",
                200,
                Some("item12"),
            ),
            exchange(
                "GET",
                "https://a.com/api/items/57?page=2",
                200,
                Some("item57"),
            ),
            post,
            missing,
        ];
        let bodies: BTreeMap<&str, &str> = [
            ("item12", r#"{"id": 12, "name": "a", "tags": ["x"]}"#),
            ("item57", r#"{"id": 57, "name": null}"#),
            ("new", r#"{"name": "a"}"#),
            ("nf", "<h1>nope</h1>"),
            ("html", "<html></html>"),
        ]
        .into_iter()
        .collect();
        let spec = build_spec(&exchanges, |h| bodies.get(h).map(|b| b.as_bytes().to_vec()));

        assert_eq!(spec["openapi"], "3.1.0");
        assert_eq!(
            spec["servers"],
            json!([{"url": "https://a.com"}, {"url": "https://cdn.b.com"}])
        );
        let paths = spec["paths"]
            .as_object()
            .map(|p| p.keys().cloned().collect::<Vec<_>>());
        assert_eq!(
            paths,
            Some(vec![
                "/api/items".into(),
                "/api/items/{id}".into(),
                "/v1/x".into()
            ])
        );
        let item = &spec["paths"]["/api/items/{id}"];
        assert_eq!(item["servers"], json!([{"url": "https://a.com"}]));
        let get = &item["get"];
        assert_eq!(
            get["parameters"],
            json!([
                {"name": "id", "in": "path", "required": true, "schema": {"type": "integer"}},
                {"name": "full", "in": "query", "required": false, "schema": {"type": "boolean"}},
                {"name": "page", "in": "query", "required": true, "schema": {"type": "integer"}},
            ])
        );
        let ok = &get["responses"]["200"]["content"]["application/json"];
        assert_eq!(ok["schema"]["required"], json!(["id", "name"]));
        assert_eq!(
            ok["schema"]["properties"]["name"]["type"],
            json!(["null", "string"])
        );
        assert_eq!(ok["example"]["id"], 12);
        let post = &spec["paths"]["/api/items"]["post"];
        assert_eq!(post["requestBody"]["required"], true);
        assert_eq!(
            post["requestBody"]["content"]["application/json"]["schema"]["properties"]["name"],
            json!({"type": "string"})
        );
        assert_eq!(
            spec["paths"]["/v1/x"]["get"]["responses"]["404"]["content"],
            json!({"text/html": {}})
        );
        Ok(())
    }
}
