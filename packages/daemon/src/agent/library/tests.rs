use super::*;
use std::fs;

const SAMPLE: &str = "---\nname: audit\ndescription: Check changes\n---\nReview the diff.\n";

fn project(cwd: &Path) -> Vec<Root> {
    roots(
        Scope::Project,
        cwd,
        &cwd.join("home"),
        &BTreeMap::new(),
        &[],
        None,
    )
    .unwrap()
}

#[test]
fn profile_skill_storage_is_not_xdg_session_storage() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path().canonicalize()?;
    let cwd = home.join("work");
    let mut env = BTreeMap::from([
        ("OMP_PROFILE".into(), "personal".into()),
        ("PI_CODING_AGENT_DIR".into(), "other".into()),
        ("XDG_DATA_HOME".into(), home.to_string_lossy().into_owned()),
    ]);
    fs::create_dir_all(home.join("omp/profiles/company"))?;
    let args = ["omp".into(), "--profile=company".into()];
    let global = roots(Scope::Global, &cwd, &home, &env, &args, None)?;
    assert_eq!(
        global[0].path,
        home.join(".omp/profiles/company/agent/skills")
    );
    let file = home.join(".omp/profiles/customer/agent/sessions/id.jsonl");
    assert_eq!(
        agent_dir(&cwd, &home, &env, &[], file.to_str())?,
        home.join(".omp/profiles/customer/agent")
    );
    env.remove("OMP_PROFILE");
    assert_eq!(agent_dir(&cwd, &home, &env, &[], None)?, cwd.join("other"));
    assert_eq!(project(&cwd)[0].path, cwd.join(".omp/skills"));
    assert!(roots(Scope::Project, &home, &home, &env, &args, None).is_err());
    Ok(())
}

#[test]
fn imported_markdown_is_reviewed_and_assets_are_never_copied_or_deleted() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let cwd = tmp.path().canonicalize()?;
    let roots = project(&cwd);
    let root = &roots[0].path;
    fs::create_dir(cwd.join("incoming"))?;
    fs::write(cwd.join("incoming/SKILL.md"), SAMPLE)?;
    fs::write(cwd.join("incoming/run.sh"), "not part of a skill install")?;
    let mut input = json!({"root":root, "path":"incoming/SKILL.md", "source":"omp"});
    let draft = operate(&cwd, &roots, Action::Import, &input)?;
    input["content"] = draft["content"].clone();
    let preview = operate(&cwd, &roots, Action::Preview, &input)?;
    assert_eq!(preview["path"], json!(root.join("audit/SKILL.md")));
    assert!(!root.exists());
    input["dir"] = preview["dir"].clone();
    operate(&cwd, &roots, Action::Install, &input)?;
    let dir = root.join("audit");
    assert_eq!(fs::read_to_string(dir.join(FILE))?, SAMPLE);
    assert!(!dir.join("run.sh").exists());
    fs::write(dir.join("guide.txt"), "preserve")?;
    let detail = operate(&cwd, &roots, Action::Inspect, &input)?;
    input["revision"] = detail["revision"].clone();
    operate(&cwd, &roots, Action::Disable, &input)?;
    assert_eq!(list(&roots)?["skills"][0]["enabled"], false);
    assert!(operate(&cwd, &roots, Action::Save, &input).is_err());
    assert!(operate(&cwd, &roots, Action::Uninstall, &input).is_err());
    let disabled = operate(&cwd, &roots, Action::Inspect, &input)?;
    input["revision"] = disabled["revision"].clone();
    operate(&cwd, &roots, Action::Enable, &input)?;
    let enabled = operate(&cwd, &roots, Action::Inspect, &input)?;
    assert_eq!(enabled["enabled"], true);
    input["revision"] = enabled["revision"].clone();
    input["content"] = json!(SAMPLE.replace("Review the diff.", "Review comments too."));
    operate(&cwd, &roots, Action::Save, &input)?;
    let edited = operate(&cwd, &roots, Action::Inspect, &input)?;
    assert_eq!(edited["content"], input["content"]);
    input["revision"] = edited["revision"].clone();
    operate(&cwd, &roots, Action::Uninstall, &input)?;
    assert!(!dir.join(FILE).exists());
    assert!(operate(&cwd, &roots, Action::Install, &input).is_err());
    assert_eq!(fs::read_to_string(dir.join("guide.txt"))?, "preserve");
    Ok(())
}

#[test]
fn toggle_does_not_rewrite_comments_nested_keys_or_body() -> Result<()> {
    let text = "---\r\ndescription: 'Read me'\r\nmeta:\r\n  enabled: false\r\nenabled: false # keep\r\nhide: true\r\n---\r\nenabled: false\r\n";
    let result = toggle(text, "read-me", true)?;
    assert_eq!(result, text.replace("false # keep", "true # keep"));
    assert_eq!(parse(&result, Some("read-me"), true)?.hide, Some(true));
    Ok(())
}

#[test]
fn invalid_input_does_not_escape_or_expose_sensitive_skills() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let cwd = tmp.path().canonicalize()?;
    let roots = project(&cwd);
    let dir = roots[0].path.join("audit");
    fs::create_dir_all(&dir)?;
    let secret = SAMPLE.replace("Check changes", "api_key=not-a-public-value");
    fs::write(dir.join(FILE), &secret)?;
    let summary = list(&roots)?;
    assert_eq!(summary["skills"], json!([]));
    assert_eq!(summary["skipped"], 1);
    let encoded = SAMPLE.replace("Check changes", r#""api\x5fkey=not-a-public-value""#);
    assert!(parse(&encoded, Some("audit"), true).is_err());
    let error = import(&cwd, ".omp/skills/audit/SKILL.md")
        .unwrap_err()
        .to_string();
    assert!(!error.contains("not-a-public-value"));
    for path in [
        "../SKILL.md",
        "/tmp/SKILL.md",
        "secrets.txt",
        "C:/audit/SKILL.md",
    ] {
        assert!(import(&cwd, path).is_err());
    }
    for name in [
        "../audit",
        "x/y",
        r"x\y",
        "NUL",
        "a.",
        "foo:stream",
        ".hidden",
    ] {
        assert!(parse(&SAMPLE.replace("audit", name), None, true).is_err());
    }
    let stale = json!({"root":cwd, "dir":"audit", "content": SAMPLE});
    assert!(operate(&cwd, &roots, Action::Install, &stale).is_err());
    assert_eq!(fs::read_to_string(dir.join(FILE))?, secret);
    Ok(())
}

#[cfg(unix)]
#[test]
fn linked_roots_directories_and_documents_never_reach_another_location() -> Result<()> {
    use std::os::unix::fs::symlink;
    let tmp = tempfile::tempdir()?;
    let cwd = tmp.path().canonicalize()?;
    let roots = project(&cwd);
    let root = &roots[0].path;
    let other = cwd.join("private");
    fs::create_dir(&other)?;
    fs::write(other.join(FILE), SAMPLE)?;
    symlink(&other, cwd.join(".omp"))?;
    let input = json!({"root":root, "source":"omp", "dir":"audit", "content":SAMPLE,
        "revision":hex::encode(Sha256::digest(SAMPLE.as_bytes()))});
    assert!(operate(&cwd, &roots, Action::Install, &input).is_err());
    assert!(!other.join("skills").exists());
    fs::remove_file(cwd.join(".omp"))?;
    fs::create_dir_all(root)?;
    let dir = root.join("audit");
    symlink(&other, &dir)?;
    assert!(operate(&cwd, &roots, Action::Inspect, &input).is_err());
    assert!(operate(&cwd, &roots, Action::Uninstall, &input).is_err());
    fs::remove_file(&dir)?;
    fs::create_dir(&dir)?;
    symlink(other.join(FILE), dir.join(FILE))?;
    assert!(operate(&cwd, &roots, Action::Disable, &input).is_err());
    fs::remove_file(dir.join(FILE))?;
    fs::hard_link(other.join(FILE), dir.join(FILE))?;
    assert!(operate(&cwd, &roots, Action::Save, &input).is_err());
    fs::remove_file(dir.join(FILE))?;
    fs::write(dir.join(FILE), SAMPLE)?;
    let mut permissions = fs::metadata(dir.join(FILE))?.permissions();
    permissions.set_readonly(true);
    fs::set_permissions(dir.join(FILE), permissions)?;
    assert!(operate(&cwd, &roots, Action::Disable, &input).is_err());
    assert_eq!(fs::read_to_string(dir.join(FILE))?, SAMPLE);
    assert_eq!(fs::read_to_string(other.join(FILE))?, SAMPLE);
    Ok(())
}
