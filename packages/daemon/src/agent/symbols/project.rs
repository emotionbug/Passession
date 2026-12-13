//! Give servers ordinary source files, never the checkout's startup configuration,
//! tsserver plugins, compile flags, Cargo build scripts or proc-macro binaries.
use super::{
    CANCELLED, CHANGED, Plan, scan,
    tools::{Language, Tool},
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    env, fs,
    io::Read,
    path::{Component, Path, PathBuf},
};
use tokio_util::sync::CancellationToken;
use url::Url;

const TOTAL: usize = 16 << 20;
const MAX_FILES: usize = 512;
const SNAPSHOT: &str = "symbols.snapshot";

pub(super) struct Snapshot {
    _dir: tempfile::TempDir,
    pub(super) root: PathBuf,
    pub(super) plan: Plan,
    pub(super) source: String,
    pub(super) revisions: BTreeMap<String, String>,
    pub(super) partial: bool,
}

impl Snapshot {
    pub(super) fn prepare(plan: Plan, cancel: &CancellationToken) -> Result<Self> {
        let base = env::temp_dir().canonicalize().context(SNAPSHOT)?;
        ensure!(!base.starts_with(&plan.checkout), SNAPSHOT);
        let dir = tempfile::Builder::new()
            .prefix("psess-symbols-")
            .tempdir_in(base)
            .context(SNAPSHOT)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).context(SNAPSHOT)?;
        }
        let root = dir.path().join("src");
        fs::create_dir(&root).context(SNAPSHOT)?;
        let mut remaining = TOTAL;
        let (source, revision) =
            scan::read(&plan.root, &plan.path, &mut remaining).context(CHANGED)?;
        ensure!(revision == plan.revision, CHANGED);
        write(&root, &plan.path, &source)?;
        let mut revisions = BTreeMap::from([(plan.path.clone(), revision)]);
        let (mut candidates, mut partial) = scan::inventory(&plan.root, "", 4096, cancel)?;
        // Nearby modules come first when a large checkout exceeds the copy budget.
        let folder = plan.path.rsplit_once('/').map_or("", |(dir, _)| dir);
        candidates.sort_unstable_by_key(|p| !p.starts_with(folder));
        for path in candidates {
            ensure!(!cancel.is_cancelled(), CANCELLED);
            if path == plan.path || Language::for_path(&path) != Some(plan.tool.language) {
                continue;
            }
            if remaining == 0 || revisions.len() == MAX_FILES {
                partial = true;
                break;
            }
            let Ok((text, revision)) = scan::read(&plan.root, &path, &mut remaining) else {
                partial = true;
                continue;
            };
            write(&root, &path, &text)?;
            revisions.insert(path, revision);
        }
        match plan.tool.language {
            Language::Rust => {
                let project = rust_project(&plan.root, &plan.path, &revisions, &mut partial);
                write(&root, "rust-project.json", &project.to_string())?;
            }
            Language::TypeScript => {
                let config = json!({"compilerOptions":{"noEmit":true,"allowJs":true,"checkJs":true,"jsx":"preserve","target":"ESNext","moduleResolution":"node","plugins":[],"types":[]},"typeAcquisition":{"enable":false},"files":revisions.keys().collect::<Vec<_>>()});
                write(&root, "tsconfig.json", &config.to_string())?;
            }
            Language::Cpp => {
                let commands: Vec<_> = revisions.keys().map(|file| {
                    let driver = if file.ends_with(".c") {"clang"} else {"clang++"};
                    json!({"directory":root,"file":root.join(file),"arguments":[driver,"-fsyntax-only","-I",root,"--",root.join(file)]})
                }).collect();
                write(
                    &root,
                    "compile_commands.json",
                    &serde_json::to_string(&commands)?,
                )?;
            }
        }
        ensure!(
            plan.tool == Tool::resolve(plan.tool.language, &plan.checkout)?,
            CHANGED
        );
        Ok(Self {
            _dir: dir,
            root,
            plan,
            source,
            revisions,
            partial,
        })
    }

    pub(super) fn verify(self, cancel: &CancellationToken) -> Result<()> {
        let mut remaining = TOTAL;
        for (path, revision) in &self.revisions {
            ensure!(!cancel.is_cancelled(), CANCELLED);
            let (_, current) =
                scan::read(&self.plan.root, path, &mut remaining).context(CHANGED)?;
            ensure!(*revision == current, CHANGED);
        }
        Ok(())
    }

    pub(super) fn relative(&self, uri: &str) -> Option<&str> {
        let url = Url::parse(uri).ok()?;
        if url.scheme() != "file"
            || url.host().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return None;
        }
        let path = url.to_file_path().ok()?;
        let relative = path.strip_prefix(&self.root).ok()?.to_str()?;
        #[cfg(windows)]
        let relative: &str = &relative.replace('\\', "/");
        self.revisions
            .get_key_value(relative)
            .map(|(p, _)| p.as_str())
    }
}

fn write(root: &Path, path: &str, text: &str) -> Result<()> {
    let file = root.join(path);
    fs::create_dir_all(file.parent().context(SNAPSHOT)?).context(SNAPSHOT)?;
    fs::write(file, text).context(SNAPSHOT)
}

fn manifest(dir: &Path) -> Option<toml::Value> {
    let file = dir.join("Cargo.toml");
    let meta = file.symlink_metadata().ok()?;
    if !meta.is_file() || meta.len() > 128 << 10 {
        return None;
    }
    let mut text = String::new();
    crate::files::open_no_follow(&file)
        .ok()?
        .take(128 << 10)
        .read_to_string(&mut text)
        .ok()?;
    toml::from_str(&text).ok()
}

// Resolve local dependency names against the files already admitted. Neither a
// manifest path nor an `include` directive grants access to a new host path.
fn dependency(dir: &Path, path: &str) -> Option<PathBuf> {
    let mut target = dir.to_owned();
    for part in Path::new(path).components() {
        match part {
            Component::Normal(name) => target.push(name),
            Component::CurDir => (),
            Component::ParentDir if target.pop() => (),
            _ => return None,
        }
    }
    Some(target)
}

fn rust_project(
    root: &Path,
    selected: &str,
    revisions: &BTreeMap<String, String>,
    partial: &mut bool,
) -> Value {
    let mut libs = BTreeMap::new();
    let mut modules = Vec::new();
    for file in revisions.keys() {
        let path = Path::new(file);
        let Some(name @ ("lib.rs" | "main.rs")) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let folder = path.parent().unwrap_or(Path::new(""));
        let dir = if folder.ends_with("src") {
            folder.parent().unwrap_or(folder)
        } else {
            folder
        };
        if name == "lib.rs" {
            libs.insert(dir, modules.len());
        }
        modules.push((file.as_str(), dir));
    }
    if !modules.iter().any(|(file, _)| {
        Path::new(selected).starts_with(Path::new(file).parent().unwrap_or(Path::new("")))
    }) {
        modules.push((selected, Path::new("")));
    }
    let mut crates = Vec::new();
    for (id, (file, dir)) in modules.into_iter().enumerate() {
        let package = manifest(&root.join(dir));
        let meta = package.as_ref().and_then(|v| v.get("package"));
        let edition = meta
            .and_then(|m| m.get("edition"))
            .and_then(toml::Value::as_str)
            .filter(|v| matches!(*v, "2015" | "2018" | "2021" | "2024"))
            .unwrap_or("2021");
        let mut deps = Vec::new();
        if let Some(&lib) = libs.get(dir)
            && lib != id
            && let Some(name) = meta
                .and_then(|m| m.get("name"))
                .and_then(toml::Value::as_str)
        {
            deps.push(json!({"crate":lib,"name":name.replace('-',"_")}));
        }
        if let Some(dependencies) = package
            .as_ref()
            .and_then(|m| m.get("dependencies"))
            .and_then(toml::Value::as_table)
        {
            for (name, spec) in dependencies {
                let dep = spec
                    .get("path")
                    .and_then(toml::Value::as_str)
                    .and_then(|p| dependency(dir, p));
                if let Some(&index) = dep
                    .as_deref()
                    .and_then(|d| libs.get(d))
                    .filter(|&&i| i != id)
                {
                    deps.push(json!({"crate":index,"name":name.replace('-',"_")}));
                } else {
                    *partial = true;
                }
            }
        }
        crates.push(json!({"root_module":file,"edition":edition,"deps":deps,"cfg":[],"env":{},"is_workspace_member":true}));
    }
    json!({"crates":crates})
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn symbols_rust_dependencies_only_use_admitted_local_libs() -> Result<()> {
        let dir = tempfile::tempdir()?;
        write(
            dir.path(),
            "app/Cargo.toml",
            "[dependencies]\nmy-lib = {path='../lib'}\nexternal = {path='../../outside'}\n",
        )?;
        let versions = BTreeMap::from([
            ("app/src/main.rs".into(), String::new()),
            ("lib/src/lib.rs".into(), String::new()),
        ]);
        let mut partial = false;
        let project = rust_project(dir.path(), "app/src/main.rs", &versions, &mut partial);
        assert_eq!(
            project["crates"][0]["deps"],
            json!([{"crate":1,"name":"my_lib"}])
        );
        assert!(partial);
        Ok(())
    }
}
