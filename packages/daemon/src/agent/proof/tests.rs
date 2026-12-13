use super::*;

fn agent() -> Value {
    json!({"workspaceId":"local","cwd":"/repo"})
}

fn board() -> Value {
    json!({"revision":"first","finalChecks":["Works offline"],"tasks":[
        {"id":1,"workspaceId":"local","cwd":"/repo","lane":"review","spec":{"title":"Open a file","brief":"No network access"},"attempts":[{"agentId":"ours"}]},
        {"id":2,"workspaceId":"other","cwd":"/repo","lane":"review","spec":{"title":"Private","brief":"Elsewhere"},"attempts":[{"agentId":"theirs"}]},
        {"id":3,"workspaceId":"local","cwd":"/repo/subdir","lane":"done","spec":{"title":"Nested","brief":"Elsewhere"},"attempts":[]}
    ]})
}

#[test]
fn an_edit_cannot_be_replayed_after_a_different_owner_save_or_host_observation() -> Result<()> {
    let mut store = Store::default();
    let mut input = selected();
    let observation = key(&("project", "local", "/repo", "board-v1", "tree-a"))?;
    input["revision"] = json!(key(&(&observation, &store.revision))?);
    reviewed(&input, &observation, &store)?;
    for changed in [
        ("other", "local", "/repo", "board-v1", "tree-a"),
        ("project", "other", "/repo", "board-v1", "tree-a"),
        ("project", "local", "/repo/subdir", "board-v1", "tree-a"),
        ("project", "local", "/repo", "board-v2", "tree-a"),
        ("project", "local", "/repo", "board-v1", "tree-b"),
    ] {
        assert!(reviewed(&input, &key(&changed)?, &store).is_err());
    }
    store.revision = "another owner save".into();
    assert!(reviewed(&input, &observation, &store).is_err());
    Ok(())
}

fn explorer() -> Value {
    json!({"id":"test","proof":"tree","startedAt":"now","status":"passed","commands":["cargo test"],
        "results":[{"command":"cargo test","status":"passed","exitCode":0,"partial":false}]})
}

fn evidence(source: Value) -> Result<Evidence> {
    let mut evidence = Evidence {
        runs: runs::collect(&[source], &Value::Null, Some("tree"))?,
        ..Default::default()
    };
    evidence.files.insert(
        "src/main.rs".into(),
        File {
            digest: "contents".into(),
            changed: true,
            committed: false,
            captures: BTreeSet::new(),
        },
    );
    Ok(evidence)
}

fn selected() -> Value {
    json!({"id":"card:1","files":["src/main.rs"],"runs":["test"]})
}

#[test]
fn a_directory_cannot_bind_a_sibling_card_capture_or_supplied_result() -> Result<()> {
    let mut store = Store::default();
    let rows = requirements(&board(), &agent(), &store)?;
    assert_eq!(
        rows.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        ["card:1", "criterion:0"]
    );
    let mut tree = selection::Checkout::default();
    tree.digests.insert("other.rs".into(), "same".into());
    let mut observed = Evidence::default();
    let captures = json!([{"agent":"theirs","files":[{"path":"other.rs","changed":true,"conflict":false,"digest":"same"}]}]);
    observed.files(
        &tree,
        &board(),
        &agent(),
        &captures,
        &store,
        &BTreeSet::new(),
    )?;
    assert!(observed.files.is_empty());
    let observed = evidence(explorer())?;
    for (field, value) in [
        ("id", json!("card:2")),
        ("files", json!(["../sibling.rs"])),
        ("runs", json!([{"status":"passed"}])),
        ("runs", json!(["foreign"])),
    ] {
        let mut input = selected();
        input[field] = value;
        assert!(observed.save(&mut store, &rows, &input).is_err());
    }
    assert!(store.links.is_empty());
    Ok(())
}

#[test]
fn retained_links_go_stale_after_file_card_or_run_replacement() -> Result<()> {
    let mut store = Store::default();
    let mut mission = board();
    let rows = requirements(&mission, &agent(), &store)?;
    let mut observed = evidence(explorer())?;
    observed.save(&mut store, &rows, &selected())?;
    let bytes = serde_json::to_vec(&store)?;
    let saved: Store = serde_json::from_slice(&bytes)?;
    let links = saved.links.get("card:1");
    assert_eq!(observed.row(&rows[0], links)["status"], "satisfied");
    mission["tasks"][0]["spec"]["brief"] = json!("Use a different format");
    let revised = requirements(&mission, &agent(), &saved)?;
    assert_eq!(observed.row(&revised[0], links)["status"], "stale");
    observed.files.get_mut("src/main.rs").unwrap().digest = "other".into();
    assert_eq!(observed.row(&rows[0], links)["status"], "stale");
    let mut old = explorer();
    old["proof"] = json!("older");
    assert_eq!(evidence(old)?.row(&rows[0], links)["status"], "stale");
    let mut pruned = evidence(explorer())?;
    pruned.runs.clear();
    assert_eq!(pruned.row(&rows[0], links)["status"], "stale");
    Ok(())
}

#[test]
fn owner_can_correct_a_link_but_omissions_and_legacy_runs_never_satisfy_it() -> Result<()> {
    let mut store = Store::default();
    let observed = evidence(explorer())?;
    let mut input = json!({"id":"","title":"Read without a connection","files":[],"runs":[]});
    let id = observed.save(&mut store, &[], &input)?;
    let rows = requirements(&board(), &agent(), &store)?;
    let row = rows.last().unwrap();
    assert_eq!(observed.row(row, None)["status"], "missing");
    input["id"] = json!(id);
    input["files"] = json!(["src/main.rs"]);
    observed.save(&mut store, &rows, &input)?;
    assert_eq!(
        observed.row(row, store.links.get(&id))["status"],
        "unverified"
    );
    input["runs"] = json!(["test"]);
    observed.save(&mut store, &rows, &input)?;
    let links = store.links.get(&id);
    assert_eq!(observed.row(row, links)["status"], "satisfied");
    for (field, value, status) in [
        ("proof", Value::Null, "unverified"),
        ("status", json!("failed"), "failed"),
        ("results", json!([]), "unverified"),
    ] {
        let mut run = explorer();
        run[field] = value;
        assert_eq!(evidence(run)?.row(row, links)["status"], status);
    }
    let mut shell = evidence(explorer())?;
    shell.runs = runs::collect(
        &[],
        &json!({"id":"test","active":false,"phase":"passed","commands":["true"],
        "rounds":[{"proof":"tree","passed":true,"cancelled":false,"results":[{"command":"true","exitCode":0,"status":"passed","partial":false}]}]}),
        Some("tree"),
    )?;
    assert_eq!(shell.row(row, links)["status"], "unverified");
    Ok(())
}
