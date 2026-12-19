use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::transport::hosts::HostClient;

const DEFAULT_LIMIT: usize = 20;
const MAX_LIMIT: usize = 100;

pub(in crate::mcp) fn model_definition() -> Value {
    json!({
        "name": "list_remote_models",
        "title": "List remote models",
        "description": "Find models available for a new agent on one registered peer. Copy models[].providerModel unchanged into create_remote_agent.provider and use the same serverId. Follow nextCursor with the same serverId, cwd, provider and query. If loading is true, the destination is still discovering providers; retry without a cursor when you need a more complete list.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "serverId": {"type":"string", "minLength":1, "description":"An online hosts[].serverId from list_connected_daemons. Do not use self.serverId or a registrationId."},
                "cwd": {"type":"string", "minLength":1, "x-trim":true, "description":"Directory on the destination daemon. Use the intended agent's cwd for workspace-specific models. Omit to use the destination's global catalog."},
                "provider": {"type":"string", "minLength":1, "x-trim":true, "description":"Exact destination provider ID, without a model (for example codex). Omit to search all ready providers."},
                "query": {"type":"string", "minLength":1, "x-trim":true, "description":"Case-insensitive substring of the model ID or label."},
                "limit": {"type":"integer", "minimum":1, "maximum":MAX_LIMIT, "default":DEFAULT_LIMIT, "description":"Maximum number of models to return."},
                "cursor": {
                    "type":"object", "description":"The previous page's nextCursor. Omit to start at the beginning.",
                    "properties":{"revision":{"type":"string", "pattern":"^[0-9a-f]{64}$"}, "offset":{"type":"integer", "minimum":0}},
                    "required":["revision", "offset"], "additionalProperties":false
                }
            },
            "required": ["serverId"],
            "additionalProperties": false
        }
    })
}

#[derive(Deserialize)]
struct Cursor<'a> {
    revision: &'a str,
    offset: usize,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListRequest<'a> {
    server_id: &'a str,
    cwd: Option<&'a str>,
    provider: Option<&'a str>,
    query: Option<&'a str>,
    limit: usize,
    #[serde(borrow)]
    cursor: Option<Cursor<'a>>,
}

pub(super) async fn list(client: &HostClient, input: &Value) -> Result<Value> {
    let options = ListRequest::deserialize(input).context("Invalid remote model query")?;
    let mut message = json!({"type":"get_providers_snapshot_request"});
    if let Some(cwd) = options.cwd {
        message["cwd"] = json!(cwd);
    }
    let snapshot = super::request(client, message, "get_providers_snapshot_response").await?;
    super::payload_error(&snapshot)?;
    options.project(&snapshot)
}

impl ListRequest<'_> {
    fn project(&self, snapshot: &Value) -> Result<Value> {
        // Only ID and label are needed; expanding compact thinking sets would
        // copy model metadata that is never returned by this tool.
        let entries = snapshot.get("compactSnapshot").unwrap_or(snapshot)["entries"]
            .as_array()
            .context("Destination provider snapshot has no entries array")?;
        let query = self.query.map(str::to_lowercase);
        let offset = self.cursor.as_ref().map_or(0, |cursor| cursor.offset);
        let mut models = Vec::with_capacity(self.limit);
        let mut total = 0;
        let mut loading = false;
        let mut revision = Sha256::new();
        revision.update(b"psess:remote-model-catalog:v1");
        serde_json::to_writer(
            crate::digest::DigestWriter(&mut revision),
            &(self.server_id, self.cwd, self.provider, query.as_deref()),
        )?;
        for entry in entries {
            if entry["enabled"] != true {
                continue;
            }
            let provider = entry["provider"]
                .as_str()
                .filter(|id| !id.is_empty() && id.trim() == *id && !id.contains('/'))
                .context("Destination provider snapshot contains an invalid provider ID")?;
            if self.provider.is_some_and(|filter| filter != provider) {
                continue;
            }
            match entry["status"].as_str() {
                Some("loading") => {
                    loading = true;
                    continue;
                }
                Some("ready") => {}
                _ => continue,
            }
            let catalog = entry["models"].as_array().with_context(|| {
                format!("Destination provider '{provider}' has no models array")
            })?;
            for model in catalog {
                match &model["isSelectable"] {
                    Value::Bool(false) => continue,
                    Value::Bool(true) | Value::Null => {}
                    _ => {
                        bail!("Destination provider '{provider}' has an invalid isSelectable value")
                    }
                }
                let id = model["id"]
                    .as_str()
                    .filter(|id| !id.is_empty() && id.trim() == *id)
                    .with_context(|| {
                        format!("Destination provider '{provider}' has an invalid model ID")
                    })?;
                let label = model["label"]
                    .as_str()
                    .filter(|label| !label.is_empty())
                    .unwrap_or(id);
                if let Some(query) = &query
                    && !contains_query(id, query)
                    && !contains_query(label, query)
                {
                    continue;
                }
                serde_json::to_writer(
                    crate::digest::DigestWriter(&mut revision),
                    &(provider, id, label),
                )?;
                if total >= offset && models.len() < self.limit {
                    let mut model = json!({"label":label});
                    model["providerModel"] = Value::String(format!("{provider}/{id}"));
                    models.push(model);
                }
                total += 1;
            }
        }
        let revision = hex::encode(revision.finalize());
        if let Some(cursor) = &self.cursor {
            ensure!(
                cursor.revision == revision,
                "Destination model catalog or query changed; restart without cursor"
            );
            ensure!(
                offset <= total,
                "cursor.offset exceeds the matched model count"
            );
        }
        let next_offset = offset + models.len();
        let next_cursor = if next_offset < total {
            json!({"revision":revision, "offset":next_offset})
        } else {
            Value::Null
        };
        let mut page = json!({"total":total, "nextCursor":next_cursor, "loading":loading});
        page["models"] = Value::Array(models);
        Ok(page)
    }
}

fn contains_query(text: &str, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    if text.is_ascii() && query.is_ascii() {
        return text
            .as_bytes()
            .windows(query.len())
            .any(|window| window.eq_ignore_ascii_case(query.as_bytes()));
    }
    text.to_lowercase().contains(query)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(snapshot: &Value, mut input: Value) -> Result<Value> {
        crate::mcp::validate_input(&model_definition()["inputSchema"], &mut input)?;
        ListRequest::deserialize(&input)?.project(snapshot)
    }

    #[test]
    fn remote_models_projects_only_ready_selectable_models() {
        let snapshot = json!({"entries":[], "compactSnapshot":{
            "entries":[
                {"provider":"loading","enabled":true,"status":"loading","models":[{"id":"stale"}]},
                {"provider":"disabled","enabled":false,"status":"ready","models":[{"id":"inactive"}]},
                {"provider":"unavailable","enabled":true,"status":"unavailable","models":[{"id":"absent"}]},
                {"provider":"failed","enabled":true,"status":"error","models":[{"id":"failed"}]},
                {"provider":"opencode","enabled":true,"status":"ready","models":[
                    {"id":"vendor/model/extended","label":"Existing model","thinkingSet":0},
                    {"id":"hidden","isSelectable":false},
                    {"id":"default","isSelectable":true}
                ]}
            ],
            "thinkingSets":[{"options":[{"id":"high","label":"High"}]}]
        }});
        let page = project(&snapshot, json!({"serverId":"peer"})).unwrap();
        assert_eq!(
            page,
            json!({"models":[
                {"providerModel":"opencode/vendor/model/extended","label":"Existing model"},
                {"providerModel":"opencode/default","label":"default"}
            ],"total":2,"nextCursor":null,"loading":true})
        );
        let page = project(
            &snapshot,
            json!({"serverId":"peer","provider":"opencode","query":"EXISTING"}),
        )
        .unwrap();
        assert_eq!(page["total"], 1);
        assert_eq!(
            page["models"][0]["providerModel"],
            "opencode/vendor/model/extended"
        );
        assert_eq!(page["loading"], false);
        let page = project(&snapshot, json!({"serverId":"peer","provider":"loading"})).unwrap();
        assert_eq!(page["models"], json!([]));
        assert_eq!(page["loading"], true);
    }

    #[test]
    fn remote_models_pages_across_providers_and_rejects_changed_catalogs() {
        let mut snapshot = json!({"entries":[
            {"provider":"a","enabled":true,"status":"ready","models":[{"id":"sample/one"}]},
            {"provider":"b","enabled":true,"status":"ready","models":[{"id":"sample/two"}]}
        ]});
        let first = project(
            &snapshot,
            json!({"serverId":"peer","cwd":"/workspace","query":"sample","limit":1}),
        )
        .unwrap();
        assert_eq!(first["total"], 2);
        assert_eq!(first["models"][0]["providerModel"], "a/sample/one");
        let mut input = json!({
            "serverId":"peer", "cwd":"/workspace", "query":"sample", "cursor":first["nextCursor"]
        });
        let second = project(&snapshot, input.clone()).unwrap();
        assert_eq!(second["total"], 2);
        assert_eq!(second["models"][0]["providerModel"], "b/sample/two");
        assert!(second["nextCursor"].is_null());
        input["serverId"] = json!("another-peer");
        assert!(
            project(&snapshot, input.clone())
                .unwrap_err()
                .to_string()
                .contains("restart without cursor")
        );
        input["serverId"] = json!("peer");
        input["cursor"]["offset"] = json!(3);
        assert!(
            project(&snapshot, input.clone())
                .unwrap_err()
                .to_string()
                .contains("exceeds")
        );
        input["cursor"]["offset"] = json!(1);
        snapshot["entries"][1]["models"][0]["isSelectable"] = json!(false);
        assert!(
            project(&snapshot, input)
                .unwrap_err()
                .to_string()
                .contains("restart without cursor")
        );
    }

    #[test]
    fn remote_models_bounds_page_sizes() {
        let models: Vec<_> = (0..(MAX_LIMIT + 1))
            .map(|index| json!({"id":format!("model-{index}")}))
            .collect();
        let snapshot = json!({"entries":[
            {"provider":"codex","enabled":true,"status":"ready","models":models}
        ]});
        let default_page = project(&snapshot, json!({"serverId":"peer"})).unwrap();
        assert_eq!(
            default_page["models"].as_array().unwrap().len(),
            DEFAULT_LIMIT
        );
        let largest_page =
            project(&snapshot, json!({"serverId":"peer","limit":MAX_LIMIT})).unwrap();
        assert_eq!(largest_page["models"].as_array().unwrap().len(), MAX_LIMIT);
        assert_eq!(largest_page["nextCursor"]["offset"], MAX_LIMIT);
    }

    #[test]
    fn remote_models_rejects_invalid_input_and_malformed_snapshots() {
        let snapshot = json!({"entries":[]});
        for input in [
            json!({}),
            json!({"serverId":"peer","limit":0}),
            json!({"serverId":"peer","limit":MAX_LIMIT + 1}),
            json!({"serverId":"peer","cursor":{"offset":0}}),
        ] {
            assert!(project(&snapshot, input).is_err());
        }
        for snapshot in [
            json!({}),
            json!({"entries":[],"compactSnapshot":{}}),
            json!({"entries":[{"provider":"a","enabled":true,"status":"ready"}]}),
        ] {
            assert!(project(&snapshot, json!({"serverId":"peer"})).is_err());
        }
    }
}
