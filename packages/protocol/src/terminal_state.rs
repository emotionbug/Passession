//! The snapshot travels in a binary frame, including on clients that do not
//! consume the general session/configuration schema catalogs.
use crate::ProtocolError;
use serde_json::Value;

enum Shape {
    Object(&'static [(&'static str, bool, Shape)]),
    Array(&'static Shape),
    Text(&'static [&'static str]),
    Number,
    Boolean,
}

static SNAPSHOT: Shape = include!(concat!(env!("OUT_DIR"), "/terminal_shape.rs"));

impl Shape {
    // Only construct a JSON pointer on the failure path. Extra fields are
    // preserved, and an explicit null is not an absent optional property.
    fn check(&self, value: &Value) -> Result<(), String> {
        match (self, value) {
            (Self::Object(fields), Value::Object(object)) => {
                for &(name, required, ref shape) in *fields {
                    if let Some(child) = object.get(name) {
                        shape.check(child).map_err(|path| {
                            let key = name.replace('~', "~0").replace('/', "~1");
                            format!("/{key}{path}")
                        })?;
                    } else if required {
                        return Err(String::new());
                    }
                }
            }
            (Self::Array(item), Value::Array(values)) => {
                for (i, value) in values.iter().enumerate() {
                    item.check(value).map_err(|path| format!("/{i}{path}"))?;
                }
            }
            (Self::Text(choices), Value::String(text))
                if choices.is_empty() || choices.contains(&text.as_str()) => {}
            (Self::Number, Value::Number(_)) | (Self::Boolean, Value::Bool(_)) => {}
            _ => return Err(String::new()),
        }
        Ok(())
    }
}

pub fn validate_terminal_snapshot(value: &Value) -> Result<(), ProtocolError> {
    SNAPSHOT.check(value).map_err(ProtocolError::Schema)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binary_frames::{decode_terminal_snapshot, encode_terminal_snapshot};
    use serde_json::json;

    #[test]
    fn snapshot_retains_extensions_and_rejects_nested_malformed_values() {
        let snapshot = json!({
            "rows":1,"cols":1,"grid":[[{"char":"가","bold":true,"extra":42}]],
            "scrollback":[],"cursor":{"row":0,"col":0,"style":"bar"},
            "gridWrapped":[false],"extension":null
        });
        let encoded = encode_terminal_snapshot(&snapshot).unwrap();
        assert_eq!(decode_terminal_snapshot(&encoded).unwrap(), snapshot);
        for (path, invalid) in [
            ("/grid/0/0/bold", Value::Null),
            ("/cursor/style", json!("unknown")),
            ("/scrollback", json!([1])),
            ("/gridWrapped/0", json!(1)),
            ("/grid/0/0", json!({"fg": 0})),
            ("/rows", json!("1")),
        ] {
            let mut bad = snapshot.clone();
            *bad.pointer_mut(path).unwrap() = invalid;
            let expected = if path == "/scrollback" {
                "/scrollback/0"
            } else {
                path
            };
            assert_eq!(
                decode_terminal_snapshot(&serde_json::to_vec(&bad).unwrap()),
                Err(ProtocolError::Schema(expected.into()))
            );
            assert!(encode_terminal_snapshot(&bad).is_err());
        }
    }
}
