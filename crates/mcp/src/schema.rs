//! A server's argument schema, with its own `#/…` references written out:
//! some wires refuse a reference, and a tool list is small enough to inline.

use serde_json::{Map, Value};

/// How many references deep inlining follows before the rest stands as it is.
const DEPTH: usize = 8;

pub(crate) fn inlined(schema: &Value) -> Value {
    inline(schema, schema, &mut Vec::new())
}

fn inline(root: &Value, node: &Value, open: &mut Vec<String>) -> Value {
    let Value::Object(map) = node else {
        return match node {
            Value::Array(items) => {
                Value::Array(items.iter().map(|item| inline(root, item, open)).collect())
            }
            other => other.clone(),
        };
    };
    let mut fields: Map<String, Value> = map
        .iter()
        .filter(|(name, _)| name.as_str() != "$ref")
        .map(|(name, value)| (name.clone(), inline(root, value, open)))
        .collect();
    let Some(target) = map.get("$ref").and_then(Value::as_str) else {
        return Value::Object(fields);
    };
    let reusable = open.len() < DEPTH && !open.iter().any(|seen| seen == target);
    let Some(found) = reusable.then(|| at(root, target)).flatten() else {
        return Value::Object(fields);
    };
    open.push(target.to_string());
    let resolved = inline(root, found, open);
    open.pop();
    if let Value::Object(reached) = resolved {
        fields.extend(reached);
    }
    Value::Object(fields)
}

/// What the pointer `#/a/b` names in `root`: a reference to the document's own
/// parts, or nothing when it names none.
fn at<'a>(root: &'a Value, target: &str) -> Option<&'a Value> {
    let mut node = root;
    for part in target.strip_prefix("#/")?.split('/') {
        let part = part.replace("~1", "/").replace("~0", "~");
        node = match node {
            Value::Object(map) => map.get(part.as_str())?,
            Value::Array(items) => items.get(part.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(node)
}

#[cfg(test)]
mod tests {
    use super::inlined;
    use serde_json::json;

    #[test]
    fn a_reference_is_replaced_by_what_it_names() {
        let schema = json!({
            "properties": {
                "address": { "type": "array", "items": { "type": "string" } },
                "place": { "$ref": "#/properties/address" },
            },
        });
        let out = inlined(&schema);
        assert_eq!(
            out["properties"]["place"],
            json!({ "type": "array", "items": { "type": "string" } })
        );
    }

    // An unreadable pointer and a cycle take the same road: the reference goes.
    #[test]
    fn a_reference_into_nothing_is_dropped() {
        let schema = json!({
            "properties": {
                "nowhere": { "type": "string", "description": "x", "$ref": "#/nowhere" },
                "self": { "$ref": "#" },
            },
        });
        let out = inlined(&schema);
        assert_eq!(
            out["properties"]["nowhere"],
            json!({ "type": "string", "description": "x" })
        );
        assert!(out["properties"]["self"].get("$ref").is_none());
    }
}
