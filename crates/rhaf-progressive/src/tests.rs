use std::cell::RefCell;

use serde_json::json;

use super::{Catalog, DEFAULT_SEARCH_MAXIMUM, Dispatch, HostError, handle, search_schema};
use serde_json::{Map, Value};
use std::num::NonZeroU64;

struct Host {
    definitions: Vec<Value>,
    calls: RefCell<Vec<(String, Value)>>,
    result: Result<Value, HostError>,
}

impl Catalog for Host {
    fn list_definitions(&self) -> Result<Vec<Value>, HostError> {
        Ok(self.definitions.clone())
    }

    fn get_definition(&self, name: &str) -> Result<Value, HostError> {
        self.definitions
            .iter()
            .find(|definition| definition["name"] == name)
            .cloned()
            .ok_or_else(|| HostError::new("not_found", "no such target"))
    }
}

impl Dispatch for Host {
    fn call_target(&self, name: &str, arguments: Map<String, Value>) -> Result<Value, HostError> {
        self.calls
            .borrow_mut()
            .push((name.to_owned(), Value::Object(arguments)));
        self.result.clone()
    }
}

impl Host {
    fn fixture() -> Self {
        Self {
            definitions: vec![
                json!({"name":"Zulu","description":"literal [x] marker"}),
                json!({"name":"literalx"}),
                json!({
                    "name":"Beta[X]",
                    "description":"tool",
                    "inputSchema":{"type":"object","properties":{"value":{"type":"number"}}},
                    "outputSchema":{"type":"object"},
                    "annotations":{"readOnlyHint":true},
                    "_meta":{"preserve":"all"}
                }),
                json!({"name":"Alpha[x]"}),
            ],
            calls: RefCell::default(),
            result: Ok(json!({
                "content":[{"type":"text","text":"tool error"}],
                "structuredContent":{"typed":[1,true,null]},
                "_meta":{"preserved":true},
                "isError":true
            })),
        }
    }

    fn handle(&self, tool: &str, input: Value) -> Result<Value, HostError> {
        handle(self, self, tool, input, DEFAULT_SEARCH_MAXIMUM)
    }
}

#[test]
fn search_matches_literal_text_and_pages_in_original_name_order() -> Result<(), HostError> {
    let host = Host::fixture();
    let first = host.handle("search", json!({"query":"[X]","limit":2}))?;
    assert_eq!(
        first["structuredContent"],
        json!({"tools":[{"name":"Alpha[x]"},{"name":"Beta[X]","description":"tool"}],
            "total":3,"limit":2,"offset":0,"hasMore":true})
    );
    let next = host.handle("search", json!({"query":"[x]","offset":2}))?;
    assert_eq!(
        next["structuredContent"],
        json!({"tools":[{"name":"Zulu","description":"literal [x] marker"}],
            "total":3,"limit":10,"offset":2,"hasMore":false})
    );
    let past_end = host.handle("search", json!({"offset":u64::MAX}))?;
    assert_eq!(
        past_end["structuredContent"],
        json!({"tools":[],"total":4,"limit":10,"offset":u64::MAX,"hasMore":false})
    );
    Ok(())
}

#[test]
fn search_folds_unicode_without_changing_names() -> Result<(), HostError> {
    let mut host = Host::fixture();
    host.definitions.push(json!({"name":"Straße"}));
    let result = host.handle("search", json!({"query":"STRASSE"}))?;
    assert_eq!(
        result["structuredContent"]["tools"],
        json!([{"name":"Straße"}])
    );
    Ok(())
}

#[test]
fn configured_maximum_controls_schema_and_runtime() -> Result<(), HostError> {
    let host = Host::fixture();
    let maximum = NonZeroU64::new(2).unwrap_or(NonZeroU64::MIN);
    let schema = search_schema(maximum);
    assert_eq!(schema["properties"]["limit"]["maximum"], 2);
    assert_eq!(schema["properties"]["limit"]["default"], 2);
    assert_eq!(
        search_schema(DEFAULT_SEARCH_MAXIMUM)["properties"]["limit"]["maximum"],
        50
    );
    let default = handle(&host, &host, "search", json!({}), maximum)?;
    assert_eq!(default["structuredContent"]["limit"], 2);
    assert_eq!(default["structuredContent"]["hasMore"], true);
    for input in [
        json!({"limit":3}),
        json!({"limit":0}),
        json!({"limit":null}),
        json!({"limit":"2"}),
        json!({"limit":1.5}),
        json!({"offset":-1}),
        json!({"offset":0.5}),
        json!({"offset":18_446_744_073_709_551_616.0}),
        json!({"query":null}),
        json!({"namespace":"other-all"}),
        json!([]),
    ] {
        assert!(
            matches!(handle(&host, &host, "search", input, maximum), Err(error) if error.kind == "invalid_arguments")
        );
    }
    Ok(())
}

#[test]
fn describe_selects_exact_name_and_preserves_the_definition() -> Result<(), HostError> {
    let host = Host::fixture();
    let exact = host.handle("describe", json!({"name":"Beta[X]"}))?;
    assert_eq!(exact["structuredContent"], host.definitions[2]);
    for name in ["beta[x]", "Beta", "other-all/Beta[X]"] {
        assert!(
            matches!(host.handle("describe", json!({"name":name})), Err(error) if error.kind == "not_found")
        );
    }
    Ok(())
}

#[test]
fn invoke_preserves_arguments_and_tool_result() {
    let host = Host::fixture();
    for input in [
        json!({"name":"Beta[X]","arguments":[]}),
        json!({"name":"Beta[X]","arguments":null}),
        json!({"name":"Beta[X]"}),
    ] {
        assert!(
            matches!(host.handle("invoke", input), Err(error) if error.kind == "invalid_arguments")
        );
    }
    assert!(
        matches!(host.handle("invoke", json!({"name":"beta[x]","arguments":{}})), Err(error) if error.kind == "not_found")
    );
    assert!(host.calls.borrow().is_empty());

    let arguments = Map::from_iter([
        ("array".to_owned(), json!([3, false, null])),
        ("object".to_owned(), json!({"nested": [true, 3.5]})),
        ("text".to_owned(), json!("42")),
    ]);
    let result = host.handle("invoke", json!({"name":"Beta[X]","arguments":arguments}));
    assert_eq!(result, host.result);
    assert_eq!(
        *host.calls.borrow(),
        [("Beta[X]".to_owned(), Value::Object(arguments))]
    );
}

#[test]
fn invoke_preserves_host_error_without_replay() {
    for kind in ["denied", "timeout", "unavailable", "protocol", "execution"] {
        let mut host = Host::fixture();
        host.result = Err(HostError {
            kind: kind.to_owned(),
            message: "host detail".to_owned(),
            code: Some(-32004),
        });
        assert_eq!(
            host.handle("invoke", json!({"name":"Beta[X]","arguments":{}})),
            host.result
        );
        assert_eq!(host.calls.borrow().len(), 1);
    }
}
