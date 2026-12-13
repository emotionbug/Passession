use super::*;

fn put(root: &Path, name: &str, contents: &str) -> Result<()> {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(path, contents)?;
    Ok(())
}

#[test]
fn daemon_copies_user_records_not_lifecycle_authority() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let old = temp.path().join(".paseo");
    let new = temp.path().join(".psess");
    let retained = [
        ("config.json", r#"{"daemon":{"listen":"127.0.0.1:1234"}}"#),
        ("server-id", "srv_one"),
        ("daemon-keypair.json", r#"{"secretKeyB64":"keep"}"#),
        ("hub-credentials.json", "{}"),
        ("hosts.json", "[]"),
        ("agents/project/agent.json", r#"{"title":"paseo .paseo"}"#),
        ("agent-timelines/a/1.jsonl", "{\"message\":\"~/.paseo\"}\n"),
        ("projects/workspaces.json", "[]"),
        ("schedules/weekly.json", "{}"),
        ("uploads/upload_123/daemon.log", "attachment"),
        ("plugins/id/version/Cargo.lock", "locked"),
        ("plugins/id/version/tool", "executable"),
    ];
    for (name, bytes) in retained {
        put(&old, name, bytes)?;
    }
    let excluded = [
        "runtime/managed-processes/id.json",
        "worktrees/hash/checkout/.git",
        "worktrees/hash/checkout/edited.txt",
        "native-installation.json",
        "native-migration-credential",
        "local-credential",
        "daemon.log",
        "daemon.log.2",
        "native-update-operation.json",
        "native-update-history/id.json",
        "native-update-cache/verified-releases-v1.json",
        ".native-update-admission.lock",
        ".app-ipc/owner.lock",
        ".tray.lock",
    ];
    for name in excluded {
        put(&old, name, "old")?;
    }
    #[cfg(unix)]
    {
        fs::set_permissions(
            old.join("daemon-keypair.json"),
            fs::Permissions::from_mode(0o644),
        )?;
        fs::set_permissions(
            old.join("plugins/id/version/tool"),
            fs::Permissions::from_mode(0o755),
        )?;
    }
    assert!(import_once(&old, &new, Profile::Daemon)?);
    for (name, bytes) in retained {
        assert_eq!(fs::read_to_string(old.join(name))?, bytes);
        assert_eq!(fs::read_to_string(new.join(name))?, bytes, "{name}");
    }
    for name in excluded {
        assert!(!new.join(name).exists(), "{name}");
        assert_eq!(fs::read_to_string(old.join(name))?, "old");
    }
    #[cfg(unix)]
    {
        let mode = |path: &Path| fs::metadata(path).unwrap().mode() & 0o777;
        assert_eq!(mode(&new), 0o700);
        assert_eq!(mode(&new.join("plugins/id")), 0o700);
        assert_eq!(mode(&new.join("plugins/id/version/tool")), 0o700);
        assert_eq!(mode(&new.join("daemon-keypair.json")), 0o600);
        assert_eq!(mode(&old.join("daemon-keypair.json")), 0o644);
    }
    fs::write(new.join("server-id"), "srv_changed")?;
    assert_eq!(fs::read_to_string(old.join("server-id"))?, "srv_one");
    Ok(())
}

#[test]
fn live_or_uncertain_supervisor_blocks_import_without_changing_the_lock() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let old = temp.path().join(".paseo");
    let new = temp.path().join(".psess");
    put(&old, "server-id", "srv_one")?;
    let live = format!(
        r#"{{"pid":{},"startedAt":"2026-11-02T00:00:00Z","hostname":"host"}}"#,
        std::process::id()
    );
    for contents in [live.as_str(), "", "{partial"] {
        put(&old, "paseo.pid", contents)?;
        assert!(require_stopped(&old).is_err());
        assert!(import_once(&old, &new, Profile::Daemon).is_err());
        assert!(!new.exists());
        assert_eq!(fs::read_to_string(old.join("paseo.pid"))?, contents);
    }
    put(&old, "paseo.pid", r#"{"pid":2147483647}"#)?;
    require_stopped(&old)?;
    assert!(import_once(&old, &new, Profile::Daemon)?);
    assert!(!new.join("paseo.pid").exists());
    assert!(old.join("paseo.pid").exists());
    Ok(())
}

#[test]
fn existing_profile_wins_even_if_old_daemon_is_running() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let old = temp.path().join("old");
    let new = temp.path().join("new");
    assert!(!import_once(&old, &new, Profile::Daemon)?);
    assert!(!new.exists());
    put(&old, "paseo.pid", &std::process::id().to_string())?;
    put(&old, "server-id", "before")?;
    put(&new, "projects/projects.json", "[]")?;
    assert!(!import_once(&old, &new, Profile::Daemon)?);
    assert!(!new.join("server-id").exists());
    assert_eq!(
        fs::read_to_string(new.join("projects/projects.json"))?,
        "[]"
    );
    Ok(())
}

#[test]
fn desktop_preserves_nested_native_state_but_not_updaters_or_locks() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let old = temp.path().join("old/support");
    let new = temp.path().join("new/support");
    let retained = [
        "paseo-native/state.json",
        "paseo-native/layout-main.json",
        "paseo-native/replica-host.json",
        "paseo-native/composer-blobs/image",
        "paseo-native/tailnet/tailscaled.enc",
        "shared_preferences.json",
        "desktop-settings.json",
        "window-main.json",
        "platform-preferences.json",
    ];
    let excluded = [
        "paseo-native/state.lock",
        "paseo-native/tailnet/runtime.lock",
        "desktop-components/objects/bin",
        "desktop-app-update/journal.json",
        "desktop-release-check/verified-releases-v1.json",
        "desktop-main.log",
    ];
    for name in retained.into_iter().chain(excluded) {
        put(&old, name, "{}")?;
    }
    assert!(import_once(&old, &new, Profile::Desktop)?);
    assert!(!new.join("paseo-native").exists());
    for name in retained {
        assert_eq!(
            fs::read_to_string(new.join(name.replace("paseo-native", "psess-native")))?,
            "{}",
            "{name}"
        );
    }
    for name in excluded {
        assert!(
            !new.join(name.replace("paseo-native", "psess-native"))
                .exists(),
            "{name}"
        );
    }
    let marker = new.join("psess-native/tailnet/.psess-import-key");
    assert!(fs::read(marker)?.is_empty());
    assert!(!old.join("paseo-native/tailnet/.psess-import-key").exists());
    Ok(())
}

#[test]
fn native_import_retries_after_conflict_without_publishing_partial_state() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let old = temp.path().join("paseo-native");
    let new = temp.path().join("psess-native");
    fs::create_dir(&new)?;
    put(&old, "layout-main.json", "{\"name\":\"old\"}")?;
    put(&old, "tailnet/tailscaled.enc", "node")?;
    put(&old, "tailnet/.psess-import-key", "conflict")?;
    put(
        temp.path(),
        ".psess-import-interrupted/layout-main.json",
        "partial",
    )?;
    assert!(import_once(&old, &new, Profile::Native).is_err());
    assert!(fs::read_dir(&new)?.next().is_none());
    fs::remove_file(old.join("tailnet/.psess-import-key"))?;
    assert!(import_once(&old, &new, Profile::Native)?);
    assert_eq!(
        fs::read_to_string(new.join("layout-main.json"))?,
        "{\"name\":\"old\"}"
    );
    assert!(new.join("tailnet/.psess-import-key").is_file());
    fs::write(new.join("layout-main.json"), "updated")?;
    assert!(!import_once(&old, &new, Profile::Native)?);
    assert_eq!(fs::read_to_string(new.join("layout-main.json"))?, "updated");
    Ok(())
}

#[test]
fn concurrent_imports_publish_one_complete_tree() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let new = temp.path().join("new");
    let barrier = std::sync::Barrier::new(2);
    let sources = [temp.path().join("a"), temp.path().join("b")];
    for (source, name) in sources.iter().zip(["a", "b"]) {
        put(source, "state.json", name)?;
        put(source, name, name)?;
    }
    let [first, second] = std::thread::scope(|scope| {
        let barrier = &barrier;
        let destination = &new;
        let threads = sources.each_ref().map(|source| {
            scope.spawn(move || {
                barrier.wait();
                import_once(source, destination, Profile::Native)
            })
        });
        threads.map(|t| t.join().unwrap())
    });
    assert_ne!(first?, second?);
    let winner = fs::read_to_string(new.join("state.json"))?;
    assert_eq!(fs::read_to_string(new.join(&winner))?, winner);
    assert_eq!(fs::read_dir(&new)?.count(), 2);
    Ok(())
}

#[test]
fn server_identity_is_read_only_and_missing_is_distinct_from_invalid() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path().join("home");
    assert_eq!(stored_server_id(&home)?, None);
    assert!(!home.exists());
    fs::create_dir(&home)?;
    assert_eq!(stored_server_id(&home)?, None);
    put(&home, "server-id", "  srv_saved\n")?;
    assert_eq!(stored_server_id(&home)?.as_deref(), Some("srv_saved"));
    assert_eq!(fs::read_to_string(home.join("server-id"))?, "  srv_saved\n");
    put(&home, "server-id", "  \n")?;
    assert!(stored_server_id(&home).is_err());
    put(&home, "server-id", &"x".repeat(65537))?;
    assert!(stored_server_id(&home).is_err());
    #[cfg(unix)]
    {
        fs::remove_file(home.join("server-id"))?;
        put(temp.path(), "outside", "srv_external")?;
        std::os::unix::fs::symlink(temp.path().join("outside"), home.join("server-id"))?;
        assert!(stored_server_id(&home).is_err());
    }
    Ok(())
}

#[cfg(not(target_os = "android"))]
#[test]
fn active_client_save_blocks_import_until_the_writer_finishes() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let old = temp.path().join("paseo-native");
    let new = temp.path().join("psess-native");
    put(&old, "state.json", "before")?;
    let writer = File::create(old.join("state.lock"))?;
    writer.try_lock()?;
    assert!(import_once(&old, &new, Profile::Native).is_err());
    assert!(!new.exists());
    put(&old, "state.json", "after")?;
    drop(writer);
    assert!(import_once(&old, &new, Profile::Native)?);
    assert_eq!(fs::read_to_string(new.join("state.json"))?, "after");
    assert!(!new.join("state.lock").exists());
    assert!(!new.join("tailnet/.psess-import-key").exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn links_and_special_entries_are_never_followed_and_identity_cannot_disappear() -> Result<()> {
    use std::os::unix::{fs::symlink, net::UnixListener};
    let temp = tempfile::tempdir()?;
    let old = temp.path().join("old");
    let new = temp.path().join("new");
    put(&old, "uploads/item/file", "attachment")?;
    put(temp.path(), "outside/secret", "private")?;
    let secret = temp.path().join("outside/secret");
    symlink(&secret, old.join("uploads/item/link"))?;
    symlink(temp.path().join("outside"), old.join("uploads/alias"))?;
    let _listener = UnixListener::bind(old.join("uploads/socket"))?;
    symlink(&secret, old.join("daemon-keypair.json"))?;
    assert!(import_once(&old, &new, Profile::Daemon).is_err());
    assert!(!new.exists());
    fs::remove_file(old.join("daemon-keypair.json"))?;
    let alias = temp.path().join("alias");
    symlink(&old, &alias)?;
    assert!(import_once(&alias, &new, Profile::Daemon).is_err());
    assert!(import_once(&alias.join(""), &new, Profile::Daemon).is_err());
    assert!(import_once(&old, &alias, Profile::Daemon).is_err());
    assert!(import_once(&old, &old.join("child/new"), Profile::Daemon).is_err());
    assert!(!old.join("child").exists());
    assert!(import_once(&old, &old.join("../new"), Profile::Daemon).is_err());
    assert!(import_once(&old, &new, Profile::Daemon)?);
    for name in ["uploads/item/link", "uploads/alias", "uploads/socket"] {
        assert!(fs::symlink_metadata(new.join(name)).is_err());
    }
    assert_eq!(
        fs::read_to_string(new.join("uploads/item/file"))?,
        "attachment"
    );
    assert_eq!(fs::read_to_string(secret)?, "private");
    Ok(())
}
