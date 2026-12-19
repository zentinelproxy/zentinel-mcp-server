//! What a model sees of a tool, and checking what it sends.
//!
//! The input schema is generated from the declared arguments, and the same
//! declaration is what a call is checked against, so the advertised schema and
//! the enforced one cannot disagree. Unknown arguments are refused
//! (`additionalProperties: false`): a model that invents a parameter is told
//! so instead of having it silently dropped.

use serde_json::{json, Map, Value};

use crate::config::{ArgType, Argument, Tool};

/// The `tools/list` entry for a tool.
pub fn listing_entry(tool: &Tool) -> Value {
    json!({
        "name": tool.name,
        "description": tool.description,
        "inputSchema": input_schema(&tool.arguments),
    })
}

/// The JSON Schema of a tool's arguments.
pub fn input_schema(arguments: &[Argument]) -> Value {
    let mut properties = Map::new();
    let mut required = Vec::new();
    for a in arguments {
        let mut p = Map::new();
        p.insert("type".into(), Value::from(a.kind.as_str()));
        if let Some(d) = &a.description {
            p.insert("description".into(), Value::from(d.clone()));
        }
        properties.insert(a.name.clone(), Value::Object(p));
        if a.required {
            required.push(Value::from(a.name.clone()));
        }
    }
    let mut schema = Map::new();
    schema.insert("type".into(), Value::from("object"));
    schema.insert("properties".into(), Value::Object(properties));
    if !required.is_empty() {
        schema.insert("required".into(), Value::Array(required));
    }
    schema.insert("additionalProperties".into(), Value::Bool(false));
    Value::Object(schema)
}

/// Check a call's arguments against the tool's declaration.
///
/// `None` and `{}` are the same: no arguments. The error is written for the
/// model that made the call, since it is returned to it as a tool error.
pub fn check_arguments<'a>(
    tool: &Tool,
    arguments: Option<&'a Value>,
) -> Result<Option<&'a Map<String, Value>>, String> {
    let args = match arguments {
        None | Some(Value::Null) => None,
        Some(Value::Object(m)) => Some(m),
        Some(_) => return Err("`arguments` must be an object".into()),
    };
    if let Some(m) = args {
        for key in m.keys() {
            if !tool.arguments.iter().any(|a| &a.name == key) {
                return Err(format!(
                    "unknown argument \"{key}\"; this tool takes: {}",
                    names(tool)
                ));
            }
        }
    }
    for a in &tool.arguments {
        match args.and_then(|m| m.get(&a.name)) {
            None | Some(Value::Null) if a.required => {
                return Err(format!("argument \"{}\" is required", a.name))
            }
            None | Some(Value::Null) => {}
            Some(v) if !has_type(v, a.kind) => {
                return Err(format!(
                    "argument \"{}\" must be a {}",
                    a.name,
                    a.kind.as_str()
                ))
            }
            Some(_) => {}
        }
    }
    Ok(args)
}

fn names(tool: &Tool) -> String {
    if tool.arguments.is_empty() {
        return "no arguments".into();
    }
    tool.arguments
        .iter()
        .map(|a| a.name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

fn has_type(v: &Value, kind: ArgType) -> bool {
    match kind {
        ArgType::String => v.is_string(),
        ArgType::Integer => v.is_i64() || v.is_u64(),
        ArgType::Number => v.is_number(),
        ArgType::Boolean => v.is_boolean(),
    }
}

/// An argument's value as it goes into a path or query string.
pub fn as_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Action, Location, Method};

    fn tool() -> Tool {
        Tool {
            name: "t".into(),
            description: "d".into(),
            source: "s".into(),
            action: Action::Request {
                method: Method::Post,
                path: "/x/{id}".into(),
            },
            arguments: vec![
                Argument {
                    name: "id".into(),
                    kind: ArgType::String,
                    required: true,
                    description: Some("The id.".into()),
                    location: Location::Path,
                },
                Argument {
                    name: "n".into(),
                    kind: ArgType::Integer,
                    required: false,
                    description: None,
                    location: Location::Body,
                },
            ],
        }
    }

    #[test]
    fn the_schema_is_the_declaration() {
        let s = input_schema(&tool().arguments);
        assert_eq!(s["type"], "object");
        assert_eq!(s["properties"]["id"]["type"], "string");
        assert_eq!(s["properties"]["id"]["description"], "The id.");
        assert_eq!(s["properties"]["n"]["type"], "integer");
        assert_eq!(s["required"], json!(["id"]));
        assert_eq!(s["additionalProperties"], false);
    }

    #[test]
    fn arguments_are_checked_against_the_declaration() {
        let t = tool();
        assert!(check_arguments(&t, Some(&json!({"id": "a", "n": 2}))).is_ok());
        assert!(check_arguments(&t, Some(&json!({"id": "a"}))).is_ok());
        assert!(check_arguments(&t, None).unwrap_err().contains("required"));
        assert!(check_arguments(&t, Some(&json!({"id": 1})))
            .unwrap_err()
            .contains("must be a string"));
        assert!(check_arguments(&t, Some(&json!({"id": "a", "n": 1.5})))
            .unwrap_err()
            .contains("integer"));
        assert!(check_arguments(&t, Some(&json!({"id": "a", "x": 1})))
            .unwrap_err()
            .contains("unknown argument \"x\""));
        assert!(check_arguments(&t, Some(&json!(["a"])))
            .unwrap_err()
            .contains("object"));
    }
}
