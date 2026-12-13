use super::*;
use std::{fs, path::PathBuf, process::Command};

fn git(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn commit(root: &Path, title: &str) -> String {
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", title]);
    git(root, &["rev-parse", "HEAD"])
}

fn init(tmp: &tempfile::TempDir) -> Result<PathBuf> {
    let root = tmp.path().canonicalize()?.join("repo");
    fs::create_dir(&root)?;
    git(&root, &["init", "-q"]);
    for (k, v) in [
        ("user.name", "Tester"),
        ("user.email", "test@example.invalid"),
        ("commit.gpgSign", "false"),
        ("core.hooksPath", ".git/hooks"),
        ("core.autocrlf", "false"),
    ] {
        git(&root, &["config", k, v]);
    }
    Ok(root)
}

#[tokio::test]
async fn traces_a_line_across_insertions_and_deletions_without_touching_index_or_siblings()
-> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = init(&tmp)?;
    let cwd = root.join("module");
    fs::create_dir(&cwd)?;
    let source = cwd.join("가격 calc.rs");
    fs::write(&source, "remove\nheader\nold\ntail\n")?;
    let good = commit(&root, "good");
    git(&root, &["tag", "release-1"]);
    fs::write(&source, "remove\nheader\nregressed\ntail\n")?;
    let origin = commit(&root, "break calculation");
    fs::write(&source, "header\nregressed\ntail\n")?;
    fs::write(root.join("outside.rs"), "regressed\n")?;
    let head = commit(&root, "remove first line");
    fs::write(&source, "insert\nheader\nregressed\ntail\n")?;
    git(&root, &["add", "module"]);
    fs::write(&source, "insert\nmore\nheader\nregressed\ntail\n")?;
    let index = fs::read(root.join(".git/index"))?;
    let cancel = CancellationToken::new();
    let history = Git::new(&cwd, &cancel)?;
    assert_eq!(history.resolve("release-1", &head).await?, good);
    let query = Query::parse(&json!({"path":"가격 calc.rs:4"}), &cwd)?;
    let trace = history.trace(&query, &good, &head).await?;
    let rows = serde_json::to_value(trace.candidates)?;
    assert_eq!(rows[0]["sha"], origin);
    assert_eq!(rows[0]["hits"][0]["origin"], true);
    assert_eq!(rows[0]["hits"][0]["new"], 3);
    assert_eq!(rows[1]["sha"], "");
    assert_eq!(rows[1]["hits"][0]["added"], 2);
    let query = Query::parse(&json!({"literal":"regressed"}), &cwd)?;
    let trace = history.trace(&query, &good, &head).await?;
    assert_eq!(trace.candidates.len(), 1);
    assert_eq!(trace.candidates[0].sha, origin);
    assert_eq!(fs::read(root.join(".git/index"))?, index);
    assert_eq!(
        fs::read_to_string(source)?,
        "insert\nmore\nheader\nregressed\ntail\n"
    );
    Ok(())
}

#[tokio::test]
async fn resolves_only_unambiguous_ancestor_refs_or_full_ids() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = init(&tmp)?;
    fs::write(root.join("file"), "before")?;
    let base = commit(&root, "base");
    git(&root, &["branch", "duplicate"]);
    fs::write(root.join("file"), "after")?;
    let later = commit(&root, "later");
    git(&root, &["tag", "duplicate"]);
    let cancel = CancellationToken::new();
    let history = Git::new(&root, &cancel)?;
    for name in [
        "duplicate",
        "HEAD~1",
        "HEAD:file",
        "--help",
        "a..b",
        &base[..10],
    ] {
        assert!(history.resolve(name, &later).await.is_err(), "{name}");
    }
    assert!(history.resolve(&later, &base).await.is_err());
    assert_eq!(history.resolve("refs/heads/duplicate", &later).await?, base);
    assert_eq!(history.resolve(&base, &later).await?, base);
    Ok(())
}

#[tokio::test]
async fn worktree_literal_finds_untracked_capture_but_not_a_restored_or_unrelated_file()
-> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = init(&tmp)?;
    let home = tmp.path().join("home");
    fs::write(root.join("README"), "initial\n")?;
    let head = commit(&root, "base");
    changes::begin(
        &home,
        "project",
        root.to_str().unwrap(),
        "worker",
        &["new.txt".into()],
    )
    .await?;
    fs::write(root.join("new.txt"), "first\nneedle\n")?;
    changes::finish(&home, "project", "worker").await?;
    fs::write(root.join("other.txt"), "neEdle\n")?;
    let cancel = CancellationToken::new();
    let history = Git::new(&root, &cancel)?;
    let query = Query::parse(&json!({"literal":"needle"}), &root)?;
    let trace = history.trace(&query, &head, &head).await?;
    let hits = &trace.candidates[0].hits;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].path, "new.txt");
    let (blocks, _) = changes::trace_blocks(
        &home,
        "project",
        root.clone(),
        BTreeSet::from(["new.txt".into()]),
        cancel.clone(),
    )
    .await?;
    assert_eq!(Some(blocks[0].digest), hits[0].digest);
    assert_eq!(blocks[0].agent, "worker");
    fs::remove_file(root.join("new.txt"))?;
    assert!(
        history
            .trace(&query, &head, &head)
            .await?
            .candidates
            .is_empty()
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn tracing_never_runs_clean_filters_or_external_diff_drivers() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = init(&tmp)?;
    fs::write(
        root.join(".gitattributes"),
        "*.rs filter=sideeffect diff=sideeffect\n",
    )?;
    fs::write(root.join("file.rs"), "before\n")?;
    let head = commit(&root, "base");
    git(
        &root,
        &["config", "filter.sideeffect.clean", "touch called; cat"],
    );
    git(
        &root,
        &["config", "diff.sideeffect.textconv", "touch called; cat"],
    );
    git(&root, &["config", "diff.external", "touch called"]);
    fs::write(root.join("file.rs"), "after\n")?;
    let cancel = CancellationToken::new();
    let history = Git::new(&root, &cancel)?;
    let query = Query::parse(&json!({"literal":"after"}), &root)?;
    let trace = history.trace(&query, &head, &head).await?;
    assert_eq!(trace.candidates[0].hits[0].path, "file.rs");
    assert!(!root.join("called").exists());
    Ok(())
}

#[test]
fn diagnosis_uses_source_line_and_does_not_confuse_a_patch_header_with_file_content() -> Result<()>
{
    let query = Query::parse(
        &json!({"symptom":"thread 'x' panicked at src/lib.rs:19:42"}),
        Path::new("."),
    )?;
    assert_eq!(query.line, Some(19));
    assert_eq!(query.path, "src/lib.rs");
    let mut trace = Trace::new(query, "a");
    let patch = "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -19 +19 @@\n-old\n+++ a/spoof\n";
    trace.commit("a", "b", "changed", patch, &CancellationToken::new())?;
    assert_eq!(trace.candidates[0].hits[0].path, "src/lib.rs");
    for path in [
        "../outside",
        ".git/config",
        "*.rs",
        "src/lib.rs:0",
        ":(exclude)file",
    ] {
        assert!(Query::parse(&json!({"path":path}), Path::new(".")).is_err());
    }
    Ok(())
}

#[test]
fn links_only_completed_edits_and_same_workspace_task_scopes() {
    let page = json!({"rows":[
        {"item":{"type":"tool_call","status":"completed","detail":{"type":"edit","filePath":"main.rs"},"metadata":{"additionalEditPaths":["src/omp.rs"]}}},
        {"item":{"type":"tool_call","status":"failed","detail":{"type":"write","filePath":"failed.rs"}}},
        {"item":{"type":"tool_call","status":"completed","name":"apply_patch","input":{"files":[{"path":"codex.rs"}]}}}
    ]});
    let files = ["main.rs", "src/omp.rs", "failed.rs", "codex.rs"].map(str::to_owned);
    let found = edited(&page, Path::new("."), &BTreeSet::from(files));
    assert_eq!(
        found,
        BTreeSet::from(["main.rs", "src/omp.rs", "codex.rs"].map(str::to_owned))
    );
    let agent = json!({"cwd":"root","workspaceId":"w"});
    let mut task = json!({"cwd":"root","workspaceId":"w","attempts":[{"agentId":"a"}],"spec":{"scopes":["src"]}});
    assert!(task_matches(&task, &agent, "src/omp.rs"));
    assert!(!task_matches(&task, &agent, "src2/omp.rs"));
    task["workspaceId"] = json!("other");
    assert!(!task_matches(&task, &agent, "src/omp.rs"));
}
