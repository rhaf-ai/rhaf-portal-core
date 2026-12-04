//! Progressive MCP tool logic and the Wanaku guest entry point.

use std::num::NonZeroU64;

use num_traits::ToPrimitive;
use serde::Deserialize;
use serde_json::{Map, Number, Value, json};
use unicase::UniCase;

#[cfg(target_arch = "wasm32")]
mod component;

pub const DEFAULT_SEARCH_MAXIMUM: NonZeroU64 = match NonZeroU64::new(50) {
    Some(maximum) => maximum,
    None => NonZeroU64::MIN,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostError {
    pub kind: String,
    pub message: String,
    pub code: Option<i32>,
}

impl HostError {
    fn new(kind: &str, message: &str) -> Self {
        Self {
            kind: kind.to_owned(),
            message: message.to_owned(),
            code: None,
        }
    }
}

/// An authorized view of the enabled conventional tools for one registration.
/// Lookup uses the original name exactly.
pub trait Catalog {
    fn list_definitions(&self) -> Result<Vec<Value>, HostError>;
    fn get_definition(&self, name: &str) -> Result<Value, HostError>;
}

/// Dispatches through the host's ordinary MCP call path in the catalog's scope.
pub trait Dispatch {
    fn call_target(&self, name: &str, arguments: Map<String, Value>) -> Result<Value, HostError>;
}

pub fn search_schema(maximum: NonZeroU64) -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "query": {"type": "string"},
            "limit": {"type": "integer", "minimum": 1, "maximum": maximum.get(), "default": page_size(maximum)},
            "offset": {"type": "integer", "minimum": 0, "maximum": u64::MAX, "default": 0}
        }
    })
}

pub fn describe_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["name"],
        "properties": {"name": {"type": "string"}}
    })
}

pub fn invoke_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["name", "arguments"],
        "properties": {"name": {"type": "string"}, "arguments": {"type": "object"}}
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Search {
    #[serde(default)]
    query: String,
    #[serde(default, deserialize_with = "deserialize_limit")]
    limit: Option<NonZeroU64>,
    #[serde(default, deserialize_with = "deserialize_integer")]
    offset: u64,
}

fn deserialize_limit<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<NonZeroU64>, D::Error> {
    NonZeroU64::new(deserialize_integer(deserializer)?)
        .map(Some)
        .ok_or_else(|| serde::de::Error::custom("limit must be positive"))
}

fn deserialize_integer<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    let number = Number::deserialize(deserializer)?;
    number
        .as_u64()
        .or_else(|| {
            let value = number.as_f64()?;
            if value.fract() == 0.0 {
                value.to_u64()
            } else {
                None
            }
        })
        .ok_or_else(|| serde::de::Error::custom("expected an unsigned integer"))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Describe {
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Invoke {
    name: String,
    arguments: Map<String, Value>,
}

fn arguments<T: serde::de::DeserializeOwned>(input: Value) -> Result<T, HostError> {
    if !input.is_object() {
        return Err(HostError::new(
            "invalid_arguments",
            "expected an arguments object",
        ));
    }
    serde_json::from_value(input).map_err(|_| {
        HostError::new(
            "invalid_arguments",
            "arguments do not match the tool schema",
        )
    })
}

pub fn handle(
    catalog: &impl Catalog,
    dispatch: &impl Dispatch,
    name: &str,
    input: Value,
    maximum: NonZeroU64,
) -> Result<Value, HostError> {
    match name {
        "search" => search(catalog, &arguments(input)?, maximum).map(structured_result),
        "describe" => {
            let Describe { name } = arguments(input)?;
            exact_definition(catalog, &name).map(structured_result)
        }
        "invoke" => {
            let Invoke { name, arguments } = self::arguments(input)?;
            exact_definition(catalog, &name)?;
            dispatch.call_target(&name, arguments)
        }
        _ => Err(HostError::new("not_found", "unknown progressive tool")),
    }
}

fn exact_definition(catalog: &impl Catalog, name: &str) -> Result<Value, HostError> {
    let definition = catalog.get_definition(name)?;
    if definition["name"].as_str() == Some(name) {
        Ok(definition)
    } else {
        Err(HostError::new("not_found", "tool not found"))
    }
}

fn structured_result(value: Value) -> Value {
    Value::Object(Map::from_iter([
        ("content".to_owned(), Value::Array(Vec::new())),
        ("structuredContent".to_owned(), value),
    ]))
}

const fn page_size(maximum: NonZeroU64) -> u64 {
    if maximum.get() < 10 {
        maximum.get()
    } else {
        10
    }
}

#[derive(Deserialize, serde::Serialize)]
struct Summary {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
}

impl Summary {
    fn matches(&self, query: &str) -> bool {
        query.is_empty()
            || UniCase::new(self.name.as_str())
                .to_folded_case()
                .contains(query)
            || self.description.as_ref().is_some_and(|description| {
                UniCase::new(description.as_str())
                    .to_folded_case()
                    .contains(query)
            })
    }
}

fn search(catalog: &impl Catalog, input: &Search, maximum: NonZeroU64) -> Result<Value, HostError> {
    let limit = input
        .limit
        .map_or_else(|| page_size(maximum), NonZeroU64::get);
    if limit > maximum.get() {
        return Err(HostError::new(
            "invalid_arguments",
            "limit exceeds the configured maximum",
        ));
    }
    let query = UniCase::new(input.query.as_str()).to_folded_case();
    let mut matches = Vec::new();
    for definition in catalog.list_definitions()? {
        let summary: Summary = serde_json::from_value(definition)
            .map_err(|_| HostError::new("internal", "invalid tool definition from catalog"))?;
        if summary.matches(&query) {
            matches.push(summary);
        }
    }
    matches.sort_by(|left, right| left.name.cmp(&right.name));
    let total = matches.len();
    let offset = usize::try_from(input.offset).unwrap_or(usize::MAX);
    let page_size = usize::try_from(limit).unwrap_or(usize::MAX);
    let tools: Vec<_> = matches.into_iter().skip(offset).take(page_size).collect();
    let has_more = total.saturating_sub(offset) > tools.len();
    Ok(
        json!({"tools": tools, "total": total, "limit": limit, "offset": input.offset, "hasMore": has_more}),
    )
}

#[cfg(test)]
mod tests;
