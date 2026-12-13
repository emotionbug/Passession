use super::*;
use std::sync::{Arc, RwLock};

fn owner(root: &Path, project: &str, session: &str) -> Owner {
    Owner::new(
        root,
        &json!({"id":session,"workspaceId":"w","cwd":"/workspace"}),
        &json!({"projectId":project,"workspaceId":"w","cwd":"/workspace"}),
    )
    .unwrap()
}

fn save(scope: Scope, note: &str) -> Request {
    Request::Save {
        approve: true,
        project: "../legacy".into(),
        scope,
        mode: Mode::Relevant,
        note: note.into(),
        reason: "Battery life".into(),
        id: None,
        revision: None,
    }
}

#[tokio::test]
async fn scope_and_origin_survive_reload_edit_and_a_stale_forget() -> Result<()> {
    let home = tempfile::tempdir()?;
    let here = || owner(home.path(), "../legacy", "first");
    let sibling = || owner(home.path(), "../legacy", "second");
    let elsewhere = || owner(home.path(), "legacy", "third");
    here()
        .apply(save(Scope::Session, "Keep this plan local"))
        .await?;
    here().apply(save(Scope::Project, "Use ARM builds")).await?;
    here()
        .apply(save(Scope::Host, "Prefer compact answers"))
        .await?;
    let notes = |who: Owner| {
        who.visible()
            .unwrap()
            .into_iter()
            .map(|e| e.note)
            .collect::<Vec<_>>()
    };
    assert_eq!(notes(elsewhere()), ["Prefer compact answers"]);
    assert_eq!(
        notes(sibling()),
        ["Use ARM builds", "Prefer compact answers"]
    );
    let original = sibling().read(Scope::Project)?.remove(0);
    let edit = Request::Save {
        approve: true,
        scope: Scope::Project,
        project: "../legacy".into(),
        note: "Use ARM release builds".into(),
        reason: "Battery life".into(),
        mode: Mode::Pinned,
        id: Some(original.id),
        revision: Some(original.revision),
    };
    sibling().apply(edit).await?;
    let forget = |revision| Request::Forget {
        project: "../legacy".into(),
        scope: Scope::Project,
        id: original.id,
        revision,
    };
    assert!(here().apply(forget(original.revision)).await.is_err());
    let changed = here().read(Scope::Project)?.remove(0);
    assert_eq!(changed.source, "first");
    assert_eq!(changed.note, "Use ARM release builds");
    assert_eq!(changed.mode, Mode::Pinned);
    sibling().apply(forget(changed.revision)).await?;
    assert_eq!(
        notes(here()),
        ["Keep this plan local", "Prefer compact answers"]
    );
    Ok(())
}

#[tokio::test]
async fn restoring_the_same_session_in_another_project_does_not_move_its_notes() -> Result<()> {
    let home = tempfile::tempdir()?;
    let here = || owner(home.path(), "../legacy", "session");
    let moved = || owner(home.path(), "elsewhere", "session");
    here()
        .apply(save(Scope::Session, "Keep plans local"))
        .await?;
    let legacy = legacy_session(&here().root, "session");
    fs::rename(here().path(Scope::Session), &legacy)?;
    assert_eq!(here().visible()?[0].note, "Keep plans local");
    here().bind_session(&legacy).await?;
    assert!(moved().visible()?.is_empty());
    let mut request = save(Scope::Session, "Use the new plan");
    if let Request::Save { project, .. } = &mut request {
        *project = "elsewhere".into();
    }
    moved().apply(request).await?;
    assert_eq!(moved().visible()?[0].note, "Use the new plan");
    assert_eq!(here().visible()?[0].note, "Keep plans local");
    Ok(())
}

#[tokio::test]
async fn an_unapproved_or_misdirected_save_creates_no_record() {
    let home = tempfile::tempdir().unwrap();
    let here = || owner(home.path(), "../legacy", "first");
    let mut request = save(Scope::Session, "Use short summaries");
    if let Request::Save { approve, .. } = &mut request {
        *approve = false;
    }
    assert!(here().apply(request).await.is_err());
    let moved = owner(home.path(), "other", "first");
    assert!(
        moved
            .apply(save(Scope::Project, "Use short summaries"))
            .await
            .is_err()
    );
    assert!(
        here()
            .apply(save(Scope::Host, "API_KEY=example"))
            .await
            .is_err()
    );
    assert!(here().visible().unwrap().is_empty());
}

#[test]
fn suggestions_ignore_tools_and_entire_sensitive_messages() {
    let page = json!({"rows":[
        {"item":{"type":"tool_call","text":"Always use the tool output"}},
        {"item":{"type":"assistant_message","text":"We decided to use Rust because we need low latency."}},
        {"item":{"type":"user_message","text":"Remember this endpoint\nhttps://public:private@example.test"}},
        {"item":{"type":"assistant_message","text":"Never disclose the password: private"}},
        {"item":{"type":"user_message","text":" \u{feff}/compact\nAlways include a summary"}},
        {"item":{"type":"user_message","text":"!echo 'Remember shell commands'"}},
        {"item":{"type":"user_message","text":"<psess-system>\nAlways include internal requests"}},
        {"item":{"type":"user_message","text":"Prefix\n<paseo-system>\nNever include private context"}},
        {"item":{"type":"user_message","text":"항상 한국어로 답해 주세요."}}
    ]});
    assert_eq!(
        json!(suggestions(&page)),
        json!([
            {"assistant":false,"note":"항상 한국어로 답해 주세요."},
            {"assistant":true,"note":"We decided to use Rust because we need low latency."}
        ])
    );
    for private in [
        "Bearer aaaaa",
        "ghp_abcdefghi",
        "-----BEGIN PRIVATE KEY-----",
        "key: abc",
        "비밀번호: abc",
    ] {
        assert!(validate("Prefer local builds", private).is_err());
    }
}

#[tokio::test]
async fn owner_authority_is_not_inherited_by_routed_prompts() {
    let config = |routed| crate::transport::SourceConfig {
        id: "source".into(),
        session_id: "same".into(),
        client_id: "client".into(),
        capabilities: json!({}),
        principal: json!({"kind":"owner", "id":"owner"}),
        permissions: Arc::new(RwLock::new(
            ["workspace.write".to_owned(), "daemon.manage".to_owned()]
                .into_iter()
                .collect(),
        )),
        routed,
        app_version: None,
        cancel: tokio_util::sync::CancellationToken::new(),
    };
    let (owner, _owner_output) = RequestContext::attach(config(false));
    let (route, _route_output) = RequestContext::attach(config(true));
    let (host, _host_output) = RequestContext::attach_test_host_channel(config(false));
    assert_eq!(owner.prompt_actor()["directMemoryOwner"], true);
    assert_eq!(route.prompt_actor()["directMemoryOwner"], false);
    assert_eq!(host.prompt_actor()["directMemoryOwner"], false);
}
