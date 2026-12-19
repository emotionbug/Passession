//! Index the checked-in schemas as data. Validators still compile offline at first use.
use serde_json::Value;
use std::{
    collections::BTreeMap,
    env, fs,
    io::{BufWriter, Write},
    path::PathBuf,
};

fn union(name: &str) -> Value {
    let path = format!("schema/{name}.json");
    println!("cargo:rerun-if-changed={path}");
    let mut root: Value = serde_json::from_slice(&fs::read(&path).expect(&path)).expect(&path);
    let object = root.as_object_mut().expect("schema object");
    let draft = object.remove("$schema").expect("declared draft");
    assert_eq!(draft, "https://json-schema.org/draft/2020-12/schema");
    // Do not silently discard root-level constraints or change reference scope.
    assert!(
        object.len() == 1 && object.get("oneOf").is_some_and(Value::is_array),
        "{path}: expected an inline oneOf"
    );
    root
}

fn emit_catalog(out: &mut impl Write, name: &str, root: &Value) -> std::io::Result<()> {
    let mut by_tag = BTreeMap::new();
    for branch in root["oneOf"].as_array().unwrap() {
        let tag = branch["properties"]["type"]["const"]
            .as_str()
            .expect("string discriminator");
        assert!(
            branch["type"] == "object"
                && branch["required"]
                    .as_array()
                    .is_some_and(|required| required.iter().any(|field| field == "type")),
            "{name}/{tag}: discriminator must be required"
        );
        assert!(
            by_tag.insert(tag, branch).is_none(),
            "{name}: duplicate discriminator {tag}"
        );
    }
    writeln!(out, "static {name}: [SchemaEntry; {}] = [", by_tag.len())?;
    for (tag, branch) in by_tag {
        // After lookup, the value is already an object with this exact string
        // tag. Only omit a validator if that proves the entire checked-in schema.
        let tag_only = branch["properties"].as_object().unwrap().len() == 1
            && *branch
                == serde_json::json!({
                    "type": "object", "properties": {"type": {"type": "string", "const": tag}},
                    "required": ["type"]
                });
        let schema = (!tag_only).then(|| branch.to_string());
        writeln!(out, "SchemaEntry::new({tag:?}, {schema:?}),")?;
    }
    writeln!(out, "];")
}

fn main() -> std::io::Result<()> {
    let path = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("schema_catalogs.rs");
    let mut out = BufWriter::new(fs::File::create(path)?);
    for (direction, session_name, ws_name) in [
        ("inbound", "INBOUND", "WS_IN"),
        ("outbound", "OUTBOUND", "WS_OUT"),
    ] {
        let session = union(&format!("session-{direction}"));
        let mut ws = union(&format!("ws-{direction}"));
        let wrapper = ws["oneOf"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|b| b["properties"]["type"]["const"] == "session")
            .expect("session envelope");
        let message = &mut wrapper["properties"]["message"];
        assert!(
            *message == session,
            "ws-{direction}: nested message differs from session-{direction}"
        );
        // validate_envelope applies this exact union via the session index. Keep
        // the wrapper's required fields and every other envelope constraint.
        *message = Value::Bool(true);
        emit_catalog(&mut out, session_name, &session)?;
        emit_catalog(&mut out, ws_name, &ws)?;
    }
    out.flush()
}
