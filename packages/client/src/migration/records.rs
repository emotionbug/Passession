//! Rebase only fields owned by this installation, before publishing the copy.
//! Project paths, command lines, chat text and user-defined environment variables
//! are not installation paths, even when they mention the previous home.
use super::NATIVE_DIR;
use anyhow::{Context, Result};
use serde_json::Value;
use std::{
    fs,
    io::{ErrorKind, Write},
    path::{Component, Path},
};

fn update(path: &Path, edit: impl FnOnce(&mut Value) -> bool) -> Result<()> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).with_context(|| format!("Cannot read {}", path.display())),
    };
    // Keep unrecognized documents intact for the normal storage recovery path.
    let Ok(mut document) = serde_json::from_slice::<Value>(&bytes) else {
        return Ok(());
    };
    if edit(&mut document) {
        // This is the private staging tree, never the installed or source file.
        let mut bytes = serde_json::to_vec_pretty(&document)?;
        bytes.push(b'\n');
        let mut file = fs::File::options()
            .write(true)
            .truncate(true)
            .open(path)
            .with_context(|| format!("Cannot relocate {}", path.display()))?;
        file.write_all(&bytes)?;
        file.sync_all()?;
    }
    Ok(())
}

pub(super) fn relocate(source: &Path, destination: &Path, staging: &Path) -> Result<()> {
    update(&staging.join("config.json"), |config| {
        let rebase = |value: &mut Value, plugins_only: bool| {
            let Some(text) = value.as_str() else {
                return false;
            };
            let path = Path::new(text);
            let relative = match path.strip_prefix(source) {
                Ok(relative) => relative,
                Err(_) => match path.strip_prefix("~/.paseo") {
                    Ok(relative) => relative,
                    Err(_) => return false,
                },
            };
            if relative.as_os_str().is_empty()
                || (plugins_only && !relative.starts_with("plugins"))
                || !relative
                    .components()
                    .all(|c| matches!(c, Component::Normal(_)))
            {
                return false;
            }
            let relocated = destination.join(relative);
            let Some(text) = relocated.to_str() else {
                return false;
            };
            *value = Value::from(text);
            true
        };
        let mut changed = config
            .pointer_mut("/log/file/path")
            .is_some_and(|path| rebase(path, false));
        if let Some(plugins) = config.get_mut("plugins").and_then(Value::as_object_mut) {
            for plugin in plugins.values_mut() {
                if let Some(path) = plugin.get_mut("path") {
                    changed |= rebase(path, true);
                }
            }
        }
        changed
    })
}

pub(super) fn relocate_desktop(staging: &Path) -> Result<()> {
    let user = dirs::home_dir().context("Cannot locate the local daemon home")?;
    let state = staging.join(NATIVE_DIR).join("state.json");
    update(&state, |document| {
        rebind_local_host(document, &user.join(".paseo"), &user.join(".psess"))
    })
}

fn rebind_local_host(state: &mut Value, previous: &Path, next: &Path) -> bool {
    if state["version"].as_u64().is_some_and(|version| version > 1) {
        return false;
    }
    let old = previous.join("local-credential");
    let new = next.join("local-credential");
    let mut changed = false;
    if let Some(hosts) = state.get_mut("hosts").and_then(Value::as_array_mut) {
        for host in hosts {
            let update_connection = |connection: &mut Value| {
                if connection["localCredentialPath"].as_str().map(Path::new) == Some(&old) {
                    connection["localCredentialPath"] = Value::from(new.to_string_lossy().as_ref());
                    return true;
                }
                false
            };
            if let Some(config) = host.get_mut("config") {
                changed |= update_connection(config);
            }
            if let Some(connections) = host.get_mut("connections").and_then(Value::as_array_mut) {
                for connection in connections {
                    changed |= update_connection(connection);
                }
            }
        }
    }
    if let Some(routes) = state
        .get_mut("suppressedRoutes")
        .and_then(Value::as_array_mut)
    {
        let previous = format!("local-daemon:{}", previous.display());
        for route in routes {
            if route == &previous {
                *route = Value::from(format!("local-daemon:{}", next.display()));
                changed = true;
            }
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_managed_paths_move_not_user_text_or_external_plugins() -> Result<()> {
        let root = tempfile::tempdir()?;
        let source = root.path().join(".paseo");
        let target = root.path().join(".psess");
        let config = root.path().join("config.json");
        let old = json!({
            "log":{"file":{"path":source.join("out.log")}},
            "plugins":{
                "git":{"path":source.join("plugins/one/checkout")},
                "cargo":{"path":"~/.paseo/plugins/two/crate"},
                "private":{"path":source.join("my-repo")},
                "unrelated":{"path":root.path().join(".paseo-extra/plugins/three")},
                "escaped":{"path":source.join("plugins/../external")}
            },
            "prompt":"Use ~/.paseo/plugins/one and keep this text"
        });
        fs::write(&config, old.to_string())?;
        relocate(&source, &target, root.path())?;
        let copied: Value = serde_json::from_slice(&fs::read(config)?)?;
        assert_eq!(
            copied["plugins"]["git"]["path"],
            json!(target.join("plugins/one/checkout"))
        );
        assert_eq!(
            copied["plugins"]["cargo"]["path"],
            json!(target.join("plugins/two/crate"))
        );
        assert_eq!(copied["log"]["file"]["path"], json!(target.join("out.log")));
        for key in ["private", "unrelated", "escaped"] {
            assert_eq!(copied["plugins"][key], old["plugins"][key]);
        }
        assert_eq!(copied["prompt"], old["prompt"]);
        Ok(())
    }

    #[test]
    fn saved_local_routes_follow_the_rotated_credential_without_redirecting_custom_hosts() {
        let previous = Path::new("old");
        let next = Path::new("new");
        let local = json!({"localCredentialPath":previous.join("local-credential")});
        let other = json!({"localCredentialPath":"other/local-credential"});
        let mut state = json!({"version":1,"hosts":[{"config":local,"connections":[local,other]}],
            "suppressedRoutes":["local-daemon:old", "local-daemon:other"]});
        assert!(rebind_local_host(&mut state, previous, next));
        let host = &state["hosts"][0];
        assert_eq!(
            host["config"]["localCredentialPath"],
            json!(next.join("local-credential"))
        );
        assert_eq!(host["connections"][0], host["config"]);
        assert_eq!(host["connections"][1], other);
        assert_eq!(
            state["suppressedRoutes"],
            json!(["local-daemon:new", "local-daemon:other"])
        );
        assert!(!rebind_local_host(&mut state, previous, next));
    }
}
