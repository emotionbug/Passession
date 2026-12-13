use super::{Point, project::Snapshot, protocol::Client};
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use url::Url;

const MAX_SYMBOLS: usize = 192;
const MAX_LOCATIONS: usize = 64;
const MALFORMED: &str = "symbols.protocol";

fn point(range: &Value) -> Option<Point> {
    let start = &range["start"];
    let one_based = |key: &str| u32::try_from(start[key].as_u64()?).ok()?.checked_add(1);
    Some(Point {
        line: one_based("line")?,
        column: one_based("character")?,
    })
}

fn clean(text: &str, length: usize) -> String {
    text.chars().filter(|&c|(!c.is_control() || matches!(c,'\n'|'\t')) && !matches!(c,'\u{061c}'|'\u{200b}'..='\u{200f}'|'\u{2028}'..='\u{202e}'|'\u{2066}'..='\u{2069}'|'\u{feff}')).take(length).collect()
}

fn outline(items: &[Value], uri: &str, query: &str, rows: &mut Vec<Value>, partial: &mut bool) {
    for item in items {
        if rows.len() == MAX_SYMBOLS {
            *partial = true;
            break;
        }
        let name = item["name"].as_str().unwrap_or("");
        let range = item
            .get("selectionRange")
            .unwrap_or(&item["location"]["range"]);
        if name.is_empty() || item["location"].get("uri").is_some_and(|s| s != uri) {
            *partial = true;
        } else if query.is_empty() || name.contains(query) {
            if let Some(p) = point(range) {
                rows.push(json!({"name":clean(name,192),"point":p}));
            } else {
                *partial = true;
            }
        }
        if let Some(children) = item["children"].as_array() {
            outline(children, uri, query, rows, partial);
        }
    }
}

fn hover(result: &Value) -> Value {
    let contents = &result["contents"];
    let items = contents
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_else(|| std::slice::from_ref(contents));
    let mut text = String::new();
    let mut partial = false;
    for item in items {
        let Some(s) = item.as_str().or_else(|| item["value"].as_str()) else {
            partial |= !result.is_null();
            continue;
        };
        if !text.is_empty() {
            text.push('\n');
        }
        let remaining = 4096usize.saturating_sub(text.len());
        if s.len() > remaining {
            text.push_str(&s[..s.floor_char_boundary(remaining)]);
            partial = true;
            break;
        }
        text.push_str(s);
    }
    json!({"text":clean(&text,4096),"partial":partial})
}

fn locations(snapshot: &Snapshot, data: &Value, field: &str) -> Value {
    let mut locations = Vec::new();
    let mut partial = false;
    let rows = match data {
        Value::Array(items) => items.as_slice(),
        Value::Null => &[],
        _ => std::slice::from_ref(data),
    };
    for row in rows {
        if locations.len() == MAX_LOCATIONS {
            partial = true;
            break;
        }
        let loc = if field.is_empty() { row } else { &row[field] };
        let uri = loc.get("targetUri").unwrap_or(&loc["uri"]);
        let path = uri.as_str().and_then(|value| snapshot.relative(value));
        let range = loc
            .get("targetSelectionRange")
            .or_else(|| loc.get("selectionRange"))
            .unwrap_or(&loc["range"]);
        if let (Some(path), Some(p)) = (path, point(range)) {
            let name = clean(loc["name"].as_str().unwrap_or(""), 192);
            locations.push(json!({"name":name,"path":path,"line":p.line,"column":p.column,"revision":snapshot.revisions[path]}));
        } else {
            partial = true;
        }
    }
    json!({"locations":locations,"partial":partial})
}

async fn inspect(client: &mut Client, snapshot: &Snapshot, uri: &str, p: Point) -> Result<Value> {
    p.check(&snapshot.source)?;
    let params = json!({"textDocument":{"uri":uri},"position":p.position()});
    let mut report = json!({});
    for (key, provider, method) in [
        ("hover", "hoverProvider", "textDocument/hover"),
        (
            "definitions",
            "definitionProvider",
            "textDocument/definition",
        ),
        (
            "types",
            "typeDefinitionProvider",
            "textDocument/typeDefinition",
        ),
        (
            "references",
            "referencesProvider",
            "textDocument/references",
        ),
    ] {
        if !client.supports(provider) {
            report[key] = json!({"issue":"unsupported"});
            continue;
        }
        let mut request = params.clone();
        if key == "references" {
            request["context"] = json!({"includeDeclaration":false});
        }
        report[key] = match client.lookup(method, request).await? {
            Ok(result) if key == "hover" => {
                // A direct position can skip documentSymbol. The first AST request
                // gives servers a chance to announce their background index work.
                client.settle().await?;
                hover(&result)
            }
            Ok(result) => locations(snapshot, &result, ""),
            Err(reason) => json!({"issue":reason}),
        };
    }
    let item = if client.supports("callHierarchyProvider") {
        match client
            .lookup("textDocument/prepareCallHierarchy", params)
            .await?
        {
            Ok(items) if items.is_null() || items.as_array().is_some_and(Vec::is_empty) => {
                Err("notCallable")
            }
            Ok(items) if items.as_array().is_some_and(|rows| rows.len() > 1) => Err("ambiguous"),
            Ok(mut items)
                if items[0]["uri"]
                    .as_str()
                    .and_then(|s| snapshot.relative(s))
                    .is_some() =>
            {
                Ok(items[0].take())
            }
            Ok(_) => Err("unavailable"),
            Err(issue) => Err(issue),
        }
    } else {
        Err("unsupported")
    };
    for (key, method, field) in [
        ("callers", "callHierarchy/incomingCalls", "from"),
        ("callees", "callHierarchy/outgoingCalls", "to"),
    ] {
        report[key] = match &item {
            Ok(item) => match client.lookup(method, json!({"item":item})).await? {
                Ok(data) => locations(snapshot, &data, field),
                Err(reason) => json!({"issue":reason}),
            },
            Err(reason) => json!({"issue":reason}),
        };
    }
    Ok(report)
}

pub(super) async fn run(snapshot: &Snapshot) -> Result<Value> {
    let plan = &snapshot.plan;
    let uri = Url::from_file_path(snapshot.root.join(&plan.path))
        .map_err(|_| anyhow::anyhow!("symbols.snapshot"))?;
    let mut client = Client::open(snapshot, uri.as_str()).await?;
    let mut symbols = Vec::new();
    let mut partial = false;
    let mut selected = plan.point;
    let mut name = String::new();
    if selected.is_none() {
        ensure!(
            client.supports("documentSymbolProvider"),
            "symbols.noOutline"
        );
        let response = client
            .lookup(
                "textDocument/documentSymbol",
                json!({"textDocument":{"uri":uri}}),
            )
            .await?
            .map_err(|_| anyhow::anyhow!("symbols.noOutline"))?;
        ensure!(response.is_null() || response.is_array(), MALFORMED);
        if let Some(items) = response.as_array() {
            outline(
                items,
                uri.as_str(),
                &plan.symbol,
                &mut symbols,
                &mut partial,
            );
        }
        if !partial && !plan.symbol.is_empty() {
            let mut exact = symbols.iter().filter(|row| row["name"] == plan.symbol);
            if let Some(row) = exact.next()
                && exact.next().is_none()
            {
                selected = Some(serde_json::from_value(row["point"].clone())?);
                name = plan.symbol.clone();
            }
        }
    }
    // Drain announced indexing work before interpreting empty references/calls.
    client.settle().await?;
    let results = if let Some(p) = selected {
        inspect(&mut client, snapshot, uri.as_str(), p).await?
    } else {
        Value::Null
    };
    client.settle().await?;
    partial |= snapshot.partial || client.partial;
    client.close().await;
    Ok(
        json!({"server":plan.tool.language.server(),"path":plan.path,"revision":plan.revision,"symbol":name,"point":selected,"symbols":symbols,"results":results,"scanned":snapshot.revisions.len(),"partial":partial}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn symbols_outline_uses_nested_selection_not_parent_range_and_keeps_overloads() {
        let rows = json!([{"name":"Box","children":[{"name":"open","range":{"start":{"line":1,"character":0}},"selectionRange":{"start":{"line":2,"character":7}}},{"name":"open","location":{"uri":"file:///a","range":{"start":{"line":4,"character":1}}}}]}]);
        let mut list = Vec::new();
        let mut partial = false;
        outline(
            rows.as_array().unwrap(),
            "file:///a",
            "open",
            &mut list,
            &mut partial,
        );
        assert_eq!(list,json!([{"name":"open","point":{"line":3,"column":8}},{"name":"open","point":{"line":5,"column":2}}]).as_array().unwrap().clone());
        assert!(!partial);
    }
    #[test]
    fn symbols_hover_preserves_types_and_limits_unicode() {
        let rendered = hover(
            &json!({"contents":[{"language":"rust","value":"fn calculate() -> i64"},"한".repeat(3000)]}),
        );
        let text = rendered["text"].as_str().unwrap();
        assert!(text.starts_with("fn calculate() -> i64\n한") && text.len() <= 4096);
        assert_eq!(rendered["partial"], true);
    }
}
