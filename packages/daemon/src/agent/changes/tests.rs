use super::*;
use std::{fs, process::Command};

fn image(text: &str) -> Option<Image> {
    Some(Image {
        text: text.into(),
        mode: 0o644,
    })
}

#[test]
fn patch_is_exact_and_selection_preserves_line_endings() -> Result<()> {
    let patch = "--- a/f\n+++ b/f\n@@ -1,3 +1,3 @@\n-first\r\n+FIRST\r\n middle\r\n-last\n\\ No newline at end of file\n+LAST\n\\ No newline at end of file\n";
    let parsed = blocks::parse(patch)?;
    let before = image("first\r\nmiddle\r\nlast");
    let after = parsed[0].apply(&before)?;
    assert_eq!(after, image("FIRST\r\nmiddle\r\nLAST"));
    let changes = blocks::diff(&before, &after);
    assert_eq!(
        blocks::project(&before, &after, &before, &changes, &BTreeSet::from([1]))?,
        image("first\r\nmiddle\r\nLAST")
    );
    assert!(parsed[0].apply(&image("first\r\nother\r\nlast")).is_err());
    assert!(
        blocks::parse("--- a/f\n+++ b/f\n@@ -1 +1 @@\n-a\n+b\n@@ -1 +1 @@\n-a\n+c\n")?[0]
            .apply(&image("a\n"))
            .is_err()
    );
    Ok(())
}

#[test]
fn invalid_paths_sensitive_material_and_overlap_are_refused() {
    for path in [
        "../src/lib.rs",
        "a/../b",
        "/etc/file",
        "src/.env.local",
        "config/token.txt",
        ".git/config",
        "dir/link.key",
        "x:stream",
        "*.rs",
    ] {
        assert!(validate_path(path).is_err());
    }
    assert!(safe_text("password = 'example'").is_err());
    assert!(safe_text("a\u{202e}b").is_err());
    assert!(blocks::parse("--- /dev/null\n+++ b/../x\n@@ -0,0 +1 @@\n+new\n").is_err());
    let before = image("prefix\nuser\nsuffix\n");
    let after = image("prefix\nworker\nsuffix\n");
    let blocks = blocks::diff(&before, &after);
    assert!(
        blocks::project(
            &before,
            &after,
            &image("prefix\nbase\nsuffix\n"),
            &blocks,
            &BTreeSet::from([0])
        )
        .is_err()
    );
    assert!(blocks::project(&before, &after, &None, &blocks, &BTreeSet::from([0])).is_err());
}

#[cfg(unix)]
#[test]
fn links_and_intervening_edits_do_not_redirect_or_overwrite() -> Result<()> {
    use std::os::unix::fs::symlink;
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().canonicalize()?;
    let cwd = root.join("session");
    fs::create_dir(&cwd)?;
    fs::write(root.join("private"), "outside")?;
    symlink(&root, cwd.join("sub"))?;
    symlink(root.join("private"), cwd.join("one"))?;
    fs::hard_link(root.join("private"), cwd.join("two"))?;
    for path in ["sub/private", "one", "two"] {
        assert!(files::read(&cwd, path).is_err());
        assert!(files::replace(&cwd, path, &image("outside"), &image("changed")).is_err());
    }
    assert_eq!(fs::read_to_string(root.join("private"))?, "outside");
    fs::write(cwd.join("three"), "concurrent")?;
    assert!(files::replace(&cwd, "three", &image("original"), &None).is_err());
    assert_eq!(fs::read_to_string(cwd.join("three"))?, "concurrent");
    Ok(())
}

#[test]
fn preexisting_deletion_cannot_redirect_a_block_to_the_wrong_duplicate() {
    let head = image("left\nvalue\nright\nleft\nvalue\nright\n");
    let before = image("left\nvalue\nright\n");
    let after = image("left\nupdated\nright\n");
    assert!(
        blocks::project(
            &before,
            &after,
            &head,
            &blocks::diff(&before, &after),
            &BTreeSet::from([0]),
        )
        .is_err()
    );
}

fn git(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}
fn init(tmp: &tempfile::TempDir) -> Result<PathBuf> {
    let cwd = tmp.path().canonicalize()?.join("checkout");
    fs::create_dir(&cwd)?;
    git(&cwd, &["init", "-q"]);
    for (key, value) in [
        ("user.email", "review@example.invalid"),
        ("user.name", "Reviewer"),
        ("commit.gpgSign", "false"),
        ("core.autocrlf", "false"),
        ("core.hooksPath", ".git/hooks"),
    ] {
        git(&cwd, &["config", key, value]);
    }
    fs::write(cwd.join("f"), "base\nsecond\nold\ngap\nlast\n")?;
    fs::write(cwd.join("g"), "other\n")?;
    git(&cwd, &["add", "f", "g"]);
    git(&cwd, &["commit", "-qm", "baseline"]);
    Ok(cwd)
}

#[tokio::test]
async fn partial_commit_preserves_both_layers_and_remainder_on_same_file() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let cwd = init(&tmp)?;
    fs::write(cwd.join("f"), "staged\nsecond\nold\ngap\nlast\n")?;
    fs::write(cwd.join("g"), "already staged\n")?;
    git(&cwd, &["add", "f", "g"]);
    fs::write(cwd.join("f"), "staged\nunstaged\nold\ngap\nlast\n")?;
    let cancel = CancellationToken::new();
    let repo = Repo::open(&cwd, &cancel).await?;
    let mut set = Set::capture(repo, &cwd, "agent", Kind::Manual, &["f".into()], &cancel).await?;
    fs::write(cwd.join("f"), "staged\nunstaged\nnew\ngap\nremaining\n")?;
    set.finish(&cancel).await?;
    let input = json!({"path":"f","blocks":[0],"message":"selected only"});
    assert!(set.change(&input, "commit", &cancel).await.is_err());
    set.change(&input, "approve", &cancel).await?;
    set.change(&input, "commit", &cancel).await?;
    assert_eq!(
        git(&cwd, &["show", "HEAD:f"]),
        "base\nsecond\nnew\ngap\nlast\n"
    );
    assert_eq!(
        git(&cwd, &["show", ":f"]),
        "staged\nsecond\nnew\ngap\nlast\n"
    );
    assert_eq!(git(&cwd, &["show", "HEAD:g"]), "other\n");
    assert_eq!(git(&cwd, &["show", ":g"]), "already staged\n");
    assert_eq!(
        fs::read_to_string(cwd.join("f"))?,
        "staged\nunstaged\nnew\ngap\nremaining\n"
    );
    set.change(&json!({"path":"f","blocks":[1]}), "restore", &cancel)
        .await?;
    assert_eq!(
        fs::read_to_string(cwd.join("f"))?,
        "staged\nunstaged\nnew\ngap\nlast\n"
    );
    Ok(())
}

#[tokio::test]
async fn mission_finish_is_idempotent_and_stale_work_or_index_blocks_restore() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let cwd = init(&tmp)?;
    let home = tmp.path().join("host");
    begin(
        &home,
        "project",
        cwd.to_str().unwrap(),
        "worker",
        &["f".into(), "new".into()],
    )
    .await?;
    fs::remove_file(cwd.join("f"))?;
    fs::write(cwd.join("new"), "new\n")?;
    finish(&home, "project", "worker").await?;
    fs::write(cwd.join("new"), "changed later\n")?;
    finish(&home, "project", "worker").await?;
    let mut store = Store::load(&store_path(&home, "project")).await?;
    let set = &mut store.sets[0];
    assert!(set.files[0].after.is_none());
    assert_eq!(set.files[1].after.as_ref().unwrap().text, "new\n");
    let cancel = CancellationToken::new();
    let input = json!({"path":"new","blocks":[0]});
    assert!(set.change(&input, "restore", &cancel).await.is_err());
    assert_eq!(fs::read_to_string(cwd.join("new"))?, "changed later\n");
    git(&cwd, &["add", "-u", "f"]);
    assert!(
        set.change(&json!({"path":"f","blocks":[0]}), "restore", &cancel)
            .await
            .is_err()
    );
    assert!(!cwd.join("f").exists());
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn a_rejecting_commit_hook_does_not_stage_the_proposal() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir()?;
    let cwd = init(&tmp)?;
    let cancel = CancellationToken::new();
    let repo = Repo::open(&cwd, &cancel).await?;
    let mut set = Set::capture(repo, &cwd, "agent", Kind::Proposal, &["f".into()], &cancel).await?;
    let patch = blocks::parse("--- a/f\n+++ b/f\n@@ -1 +1 @@\n-base\n+proposed\n")?;
    let proposed = patch[0].apply(&set.files[0].before)?;
    set.files[0].finalize(proposed, true);
    set.end = Some(now());
    let input = json!({"path":"f","blocks":[0],"message":"try"});
    set.change(&input, "reject", &cancel).await?;
    assert!(set.change(&input, "apply", &cancel).await.is_err());
    assert_eq!(
        fs::read_to_string(cwd.join("f"))?,
        git(&cwd, &["show", "HEAD:f"])
    );
    set.change(&input, "approve", &cancel).await?;
    set.change(&input, "apply", &cancel).await?;
    let hook = cwd.join(".git/hooks/pre-commit");
    fs::create_dir_all(hook.parent().unwrap())?;
    fs::write(&hook, "#!/bin/sh\necho visited >hook-visited\nexit 1\n")?;
    fs::set_permissions(hook, fs::Permissions::from_mode(0o755))?;
    assert!(set.change(&input, "commit", &cancel).await.is_err());
    assert!(cwd.join("hook-visited").exists());
    assert_eq!(git(&cwd, &["show", ":f"]), git(&cwd, &["show", "HEAD:f"]));
    assert!(fs::read_to_string(cwd.join("f"))?.starts_with("proposed\n"));
    Ok(())
}
