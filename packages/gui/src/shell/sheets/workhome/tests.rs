use super::*;
use psess_gui_core::DirectorySnapshot;
use std::sync::Arc;

fn state(generation: u64, created: &str, pending: usize) -> CoreState {
    let mut state = CoreState::new(json!({"hosts":[{
        "serverId":"host","status":"connected","directoryKey":1,"live":true,
        "connectionGeneration":generation,
        "serverInfo":{"features":{"agentDesk":true,"agentStudio":true,"missionControl":true}}
    }]}));
    let directory = DirectorySnapshot {
        workspaces: Arc::new(vec![
            Arc::new(json!({"projectId":"project","id":"root","workspaceDirectory":"/repo"})),
            Arc::new(json!({"projectId":"project","id":"second","workspaceDirectory":"/branch"})),
            Arc::new(json!({"projectId":"project","id":"closing","archivingAt":"now"})),
            Arc::new(json!({"projectId":"other","id":"foreign","workspaceDirectory":"/repo"})),
        ]),
        agents: [
            json!({"id":"a","workspaceId":"root","cwd":"/repo","provider":"omp","createdAt":created,"pendingPermissionCount":pending,"backgroundWorkSummary":{"failed":1}}),
            json!({"id":"b","workspaceId":"second","cwd":"/branch","title":"Build 한글","status":"error"}),
            json!({"id":"c","workspaceId":"root","cwd":"/repo","title":"Build 한글","backgroundWorkSummary":{"failed":1},"lastUsage":{"totalCostUsd":0.5}}),
            json!({"id":"d","workspaceId":"root","cwd":"/repo","requiresAttention":true}),
            json!({"id":"e","workspaceId":"foreign","title":"Build 한글","status":"error"}),
            json!({"id":"f","workspaceId":"closing","title":"Build 한글","status":"error"}),
            json!({"id":"g","workspaceId":"root","title":"Build 한글","status":"error","archivedAt":"old"}),
        ].into_iter().map(Arc::new).collect(),
        ..Default::default()
    };
    state.directories = Arc::new([(1, Arc::new(directory))].into());
    state
}

fn target() -> PanelTarget {
    PanelTarget::agent("host", "root", "/repo", "a", "")
}

fn saved() -> Value {
    json!({"sections":["quick","pins","sessions"],"pins":["checks","futureTool"],"active":1,
        "filters":[{"name":"Idle", "directory":false,"status":"idle","query":""},
            {"name":"실패", "directory":true,"status":"failed","query":"bUILD 한글"}]})
}

#[test]
fn workhome_uses_the_same_filtered_snapshot_for_suggestions_and_navigation() {
    let state1 = state(1, "old", 1);
    let host = inbox::live_host(&state1, "host").unwrap();
    let mut prefs = Preferences::parse(&saved()).unwrap();
    let filtered = prefs.dashboard(host, &target(), "project", PAGE);
    let ids = |board: Dashboard| board.rows.into_iter().map(|r| r.id).collect::<Vec<_>>();
    assert_eq!(suggestions(&filtered.rows).next().unwrap().2, "jobs");
    assert_eq!(
        filtered.usage,
        tr_args(
            "desk.usage",
            &[("tokens", "—"), ("reports", "1"), ("cost", "$0.50")]
        )
    );
    assert_eq!(ids(filtered), ["c"]);
    prefs.filters[1].directory = false;
    assert_eq!(
        ids(prefs.dashboard(host, &target(), "project", PAGE)),
        ["b", "c"]
    );
    prefs.active = None;
    let page = prefs.dashboard(host, &target(), "project", PAGE);
    let actions = suggestions(&page.rows)
        .map(|(row, key, _)| (row.id.as_str(), key))
        .collect::<Vec<_>>();
    assert_eq!(
        actions,
        [("a", "respond"), ("b", "investigate"), ("d", "review")]
    );
    assert!(
        page.rows[0]
            .target(&state(1, "old", 0), "host", "project")
            .is_none()
    );
    assert!(
        page.rows[0]
            .target(&state(1, "new", 1), "host", "project")
            .is_none()
    );
}

#[test]
fn workhome_does_not_retarget_a_reconnected_or_replaced_owner() {
    let original = state(1, "old", 1);
    let owner = Owner::new(&original, target()).unwrap();
    assert!(owner.live(&state(2, "old", 1)).is_none());
    assert!(owner.live(&state(1, "new", 1)).is_none());
    let mut unsupported = state(1, "old", 1);
    unsupported.value_mut()["hosts"][0]["serverInfo"]["features"]["missionControl"] = json!(false);
    assert!(owner.live(&unsupported).is_none());
}

#[test]
fn workhome_layout_edits_keep_hidden_pins_and_filter_deletion_preserves_selection() {
    let prefs = Preferences::parse(&saved()).unwrap();
    let mut page = Page::Home;
    let tools = [("checks", "list-checks"), ("workhome", "layout-dashboard")];
    for action in [
        "customize",
        "pinUp:1",
        "sectionRemove:1",
        "sectionUp:1",
        "add",
        "pin:workhome",
        "sheet:back",
    ] {
        page.click(action, &prefs, &tools).unwrap();
    }
    let mut changed = page.click("save", &prefs, &tools).unwrap().unwrap();
    assert_eq!(changed.layout.pins, ["futureTool", "checks"]);
    assert_eq!(changed.layout.sections, ["sessions", "quick"]);
    changed.remove(0);
    assert_eq!(changed.current().unwrap().name, "실패");
    changed.remove(0);
    assert!(changed.current().is_none());
    assert_eq!(prefs.value(), saved());
}

#[test]
fn workhome_rejects_invalid_keys_instead_of_expanding_the_filter_or_dispatching_them() {
    let mut value = saved();
    value["filters"][1]["status"] = json!("any");
    assert!(Preferences::parse(&value).is_none());
    for pins in [
        json!(["workhome"]),
        json!(["checks", "checks"]),
        json!(["row:a"]),
    ] {
        let mut value = saved();
        value["pins"] = pins;
        assert!(Preferences::parse(&value).is_none());
    }
}
