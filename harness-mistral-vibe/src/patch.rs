//! JSON Patch (RFC 6902) with Vibe's string `append` extension.
//!
//! The app server streams history updates as patches against the entry it last sent, and sends
//! streamed assistant text as `append` operations on the growing text leaf.

use serde_json::Value;

/// Applies every operation in `operations` to `document`.
///
/// Returns the path that could not be applied; the document keeps the operations that came
/// before it, so a later patch still lands on the right shape.
pub(crate) fn apply(document: &mut Value, operations: &[Value]) -> Result<(), String> {
    for operation in operations {
        let kind = operation
            .get("op")
            .and_then(Value::as_str)
            .ok_or_else(|| "patch operation without an op".to_owned())?;
        let path = operation
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| "patch operation without a path".to_owned())?;
        let value = operation.get("value").cloned().unwrap_or(Value::Null);
        let parts = pointer(path);
        let outcome = match kind {
            "add" => add(document, &parts, value),
            "replace" => replace(document, &parts, value),
            "remove" => remove(document, &parts),
            "append" => append(document, &parts, value),
            "test" => test(document, &parts, &value),
            other => Err(format!("unsupported patch operation {other}")),
        };
        outcome.map_err(|error| format!("{error} at {path}"))?;
    }
    Ok(())
}

fn pointer(path: &str) -> Vec<String> {
    path.split('/')
        .skip(1)
        .map(|part| part.replace("~1", "/").replace("~0", "~"))
        .collect()
}

fn resolve<'a>(document: &'a Value, parts: &[String]) -> Option<&'a Value> {
    let mut current = document;
    for part in parts {
        current = match current {
            Value::Object(map) => map.get(part)?,
            Value::Array(items) => items.get(part.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(current)
}

fn resolve_mut<'a>(document: &'a mut Value, parts: &[String]) -> Option<&'a mut Value> {
    let mut current = document;
    for part in parts {
        current = match current {
            Value::Object(map) => map.get_mut(part)?,
            Value::Array(items) => items.get_mut(part.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(current)
}

fn add(document: &mut Value, parts: &[String], value: Value) -> Result<(), String> {
    let Some((last, parents)) = parts.split_last() else {
        *document = value;
        return Ok(());
    };
    let parent = resolve_mut(document, parents).ok_or_else(|| "no such parent".to_owned())?;
    match parent {
        Value::Object(map) => {
            map.insert(last.clone(), value);
            Ok(())
        }
        Value::Array(items) => {
            if last == "-" {
                items.push(value);
                return Ok(());
            }
            let index = last
                .parse::<usize>()
                .map_err(|_| format!("bad array index {last}"))?;
            if index > items.len() {
                return Err(format!("array index {index} out of range"));
            }
            items.insert(index, value);
            Ok(())
        }
        _ => Err("cannot add into a scalar".to_owned()),
    }
}

fn replace(document: &mut Value, parts: &[String], value: Value) -> Result<(), String> {
    let Some((last, parents)) = parts.split_last() else {
        *document = value;
        return Ok(());
    };
    let slot = if parents.is_empty() {
        document
    } else {
        resolve_mut(document, parents).ok_or_else(|| "no such parent".to_owned())?
    };
    match slot {
        Value::Object(map) => {
            map.insert(last.clone(), value);
            Ok(())
        }
        Value::Array(items) => {
            let index = last
                .parse::<usize>()
                .map_err(|_| format!("bad array index {last}"))?;
            let Some(slot) = items.get_mut(index) else {
                return Err(format!("array index {index} out of range"));
            };
            *slot = value;
            Ok(())
        }
        _ => Err("cannot replace a value of a scalar".to_owned()),
    }
}

fn remove(document: &mut Value, parts: &[String]) -> Result<(), String> {
    if parts.is_empty() {
        return Err("cannot remove the document".to_owned());
    }
    let last = &parts[parts.len() - 1];
    let parent = resolve_mut(document, &parts[..parts.len() - 1])
        .ok_or_else(|| "no such parent".to_owned())?;
    match parent {
        Value::Object(map) => {
            map.remove(last);
            Ok(())
        }
        Value::Array(items) => {
            let index = last
                .parse::<usize>()
                .map_err(|_| format!("bad array index {last}"))?;
            if index >= items.len() {
                return Err(format!("array index {index} out of range"));
            }
            items.remove(index);
            Ok(())
        }
        _ => Err("cannot remove a value of a scalar".to_owned()),
    }
}

/// Appends `value` to the string at `parts`, which is how Vibe streams generated text.
fn append(document: &mut Value, parts: &[String], value: Value) -> Result<(), String> {
    let Value::String(addition) = value else {
        return Err("an append takes a string".to_owned());
    };
    let Some(slot) = resolve_mut(document, parts) else {
        return Err("no such target".to_owned());
    };
    let Value::String(text) = slot else {
        return Err("an append targets a string".to_owned());
    };
    text.push_str(&addition);
    Ok(())
}

fn test(document: &mut Value, parts: &[String], expected: &Value) -> Result<(), String> {
    match resolve(document, parts) {
        Some(actual) if actual == expected => Ok(()),
        Some(_) => Err("test failed".to_owned()),
        None => Err("no such target".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn appends_streamed_text_and_replaces_scalars() {
        let mut document = json!({
            "id": "assistant-1",
            "content": [{ "type": "text", "text": "Hello" }],
            "status": { "type": "running" },
        });
        apply(
            &mut document,
            &[
                json!({ "op": "append", "path": "/content/0/text", "value": " there" }),
                json!({ "op": "replace", "path": "/status/type", "value": "idle" }),
                json!({ "op": "add", "path": "/status/activeTurnId", "value": "t-1" }),
                json!({ "op": "remove", "path": "/id", "value": null }),
            ],
        )
        .unwrap();

        assert_eq!(document["content"][0]["text"], "Hello there");
        assert_eq!(document["status"]["type"], "idle");
        assert_eq!(document["status"]["activeTurnId"], "t-1");
        assert!(document.get("id").is_none());
    }

    #[test]
    fn adds_into_arrays_and_appends_past_the_end() {
        let mut document = json!({ "items": [{ "id": "a" }] });
        apply(
            &mut document,
            &[
                json!({ "op": "add", "path": "/items/-", "value": { "id": "b" } }),
                json!({ "op": "add", "path": "/items/1", "value": { "id": "c" } }),
            ],
        )
        .unwrap();
        assert_eq!(document["items"][1]["id"], "c");
        assert_eq!(document["items"][2]["id"], "b");
    }

    #[test]
    fn reports_the_path_that_could_not_be_applied() {
        let mut document = json!({ "text": "kept" });
        let error = apply(
            &mut document,
            &[
                json!({ "op": "replace", "path": "/text", "value": "changed" }),
                json!({ "op": "append", "path": "/missing", "value": "x" }),
            ],
        )
        .unwrap_err();
        assert!(error.contains("/missing"), "{error}");
        assert_eq!(document["text"], "changed");
    }

    #[test]
    fn keeps_data_url_style_keys_escaped() {
        let mut document = json!({ "a/b": { "~x": 1 } });
        apply(
            &mut document,
            &[json!({ "op": "replace", "path": "/a~1b/~0x", "value": 2 })],
        )
        .unwrap();
        assert_eq!(document["a/b"]["~x"], 2);
    }
}
