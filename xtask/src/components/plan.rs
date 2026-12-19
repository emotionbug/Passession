//! Content-based release and CI planning. No build or publication occurs here.
use crate::{common, release};
use anyhow::{Context, Result, bail, ensure};
use psess_protocol::components::{self, ComponentId, ComponentRef, PackageRef, ReleaseInventory};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Plan {
    pub schema_version: u32,
    pub version: String,
    pub source_sha: String,
    pub channel: String,
    pub targets: Vec<TargetPlan>,
    pub no_changes: bool,
    #[serde(default)]
    pub retained_targets: BTreeMap<String, psess_protocol::components::TargetInventory>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct TargetPlan {
    pub target: String,
    pub build: Vec<ComponentId>,
    pub reuse: BTreeMap<ComponentId, ComponentRef>,
    pub inputs: BTreeMap<ComponentId, String>,
    pub package: bool,
    pub package_input_hash: String,
    pub atomic_groups: Vec<Vec<ComponentId>>,
    pub packages: Vec<PackageRef>,
}
impl TargetPlan {
    pub(crate) fn changed(&self) -> bool {
        self.package || !self.build.is_empty()
    }
}
pub(crate) fn read(path: &Path) -> Result<Plan> {
    ensure!(
        fs::metadata(path)?.len() <= 4 * 1024 * 1024,
        "Component plan too large"
    );
    let plan: Plan = serde_json::from_slice(&fs::read(path)?)?;
    validate(&plan)?;
    Ok(plan)
}
pub(crate) fn validate(plan: &Plan) -> Result<()> {
    ensure!(
        plan.schema_version == 1,
        "Unsupported component plan schema"
    );
    let version = release::version(&plan.version)?;
    ensure!(
        release::valid_sha(&plan.source_sha) && plan.channel == release::channel(&version),
        "Invalid collection identity"
    );
    let mut seen = BTreeSet::new();
    ensure!(!plan.targets.is_empty(), "Empty component target selection");
    for target in &plan.targets {
        release::target(&target.target)?;
        ensure!(seen.insert(&target.target), "Duplicate component target");
        let ids = supported(&target.target);
        ensure!(
            target.inputs.keys().copied().collect::<BTreeSet<_>>() == ids.iter().copied().collect(),
            "Incomplete input fingerprints"
        );
        let built: BTreeSet<_> = target.build.iter().copied().collect();
        ensure!(
            built.len() == target.build.len(),
            "Duplicate component build"
        );
        if target.target.starts_with("macos-") {
            ensure!(
                built.contains(&ComponentId::App) == built.contains(&ComponentId::Tailnet),
                "macOS must compile or reuse App and embedded Tailnet together"
            );
        }
        ensure!(
            target.reuse.keys().all(|id| !built.contains(id)),
            "Ambiguous build/reuse decision"
        );
        ensure!(
            built
                .union(&target.reuse.keys().copied().collect())
                .copied()
                .collect::<BTreeSet<_>>()
                == ids.into_iter().collect(),
            "Incomplete component decisions"
        );
        for hash in target
            .inputs
            .values()
            .chain(std::iter::once(&target.package_input_hash))
        {
            components::validate_sha256(hash)?;
        }
        for (id, reference) in &target.reuse {
            components::validate_component(reference, &target.target, release::REPOSITORY)?;
            ensure!(
                *id == reference.id && reference.identity.input_hash == target.inputs[id],
                "Reuse fingerprint mismatch"
            );
        }
        ensure!(
            target.atomic_groups == components::required_atomic_groups(&target.target)?,
            "Invalid target atomic groups"
        );
        ensure!(
            target.package || !target.packages.is_empty(),
            "No bootstrap package or prior package"
        );
    }
    for (target, inventory) in &plan.retained_targets {
        ensure!(
            !seen.contains(target),
            "Retained target overlaps planned target"
        );
        components::validate_target_inventory(inventory, target, release::REPOSITORY)?;
    }
    ensure!(
        plan.no_changes != plan.targets.iter().any(TargetPlan::changed),
        "Incorrect no-change decision"
    );
    Ok(())
}
pub(crate) fn supported(target: &str) -> Vec<ComponentId> {
    if target.starts_with("android-") || target.starts_with("ios-") {
        vec![ComponentId::App, ComponentId::Tailnet]
    } else {
        vec![
            ComponentId::App,
            ComponentId::Daemon,
            ComponentId::Tailnet,
            ComponentId::UpdateHelper,
        ]
    }
}
fn triple(target: &str) -> Result<&'static str> {
    Ok(common::BuildTarget::parse(target)?.triple)
}
fn command(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = Command::new("git").args(args).current_dir(root).output()?;
    ensure!(
        out.status.success(),
        "git read failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}
fn files(root: &Path) -> Result<Vec<String>> {
    let bytes = command(
        root,
        &[
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ],
    )?;
    let mut files = BTreeSet::new();
    for raw in bytes.split(|b| *b == 0).filter(|s| !s.is_empty()) {
        let path = std::str::from_utf8(raw)?.replace('\\', "/");
        if root.join(&path).exists() {
            files.insert(path);
        }
    }
    Ok(files.into_iter().collect())
}
fn documentation(path: &str) -> bool {
    (path.ends_with(".md") && !path.starts_with("skills/") && !path.contains("/resources/"))
        || path.starts_with("docs/")
        || path.starts_with(".github/ISSUE_TEMPLATE/")
        || [".gitignore", ".gitattributes", "AGENTS.md"].contains(&path)
}
fn input_bytes(root: &Path, path: &str) -> Result<Vec<u8>> {
    let full = root.join(path);
    let metadata = fs::symlink_metadata(&full)?;
    ensure!(
        metadata.file_type().is_file(),
        "Input is not a regular file: {path}"
    );
    // Collection version/build-number files are excluded by their callers. Cargo
    // library versions remain real compile inputs and must never be normalized away.
    Ok(fs::read(full)?)
}
fn fingerprint(root: &Path, paths: &BTreeSet<String>, context: &Value) -> Result<String> {
    let mut hash = Sha256::new();
    hash.update(b"psess-component-input-v1\0");
    hash.update(serde_json::to_vec(context)?);
    for path in paths {
        let bytes = input_bytes(root, path)?;
        hash.update((path.len() as u64).to_le_bytes());
        hash.update(path.as_bytes());
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    }
    Ok(hex::encode(hash.finalize()))
}

fn bind_mac_cohort(target: &str, inputs: &mut BTreeMap<ComponentId, String>) {
    if !target.starts_with("macos-") {
        return;
    }
    // The two identities describe separate code, but the same linked image.
    // Either compiler input closure changes that image, so reuse requires both.
    let mut cohort = Sha256::new();
    cohort.update(b"psess-macos-static-tailnet-v1\0");
    cohort.update(inputs[&ComponentId::App].as_bytes());
    cohort.update(inputs[&ComponentId::Tailnet].as_bytes());
    for id in [ComponentId::App, ComponentId::Tailnet] {
        let mut hash = cohort.clone();
        hash.update(id.as_str().as_bytes());
        inputs.insert(id, hex::encode(hash.finalize()));
    }
}

// The lockfile and standalone `cargo tree --target all` queries are common
// to the whole plan. Never share target-filtered metadata or resolved IDs.
type FeatureTree = BTreeMap<(String, String), Value>;
type Checksums<'a> = BTreeMap<(&'a str, &'a str, &'a str), Option<&'a str>>;

fn lockfile(root: &Path) -> Result<toml::Value> {
    Ok(toml::from_str(&fs::read_to_string(
        root.join("Cargo.lock"),
    )?)?)
}

fn checksums(lock: &toml::Value) -> Result<Checksums<'_>> {
    let mut checksums = BTreeMap::new();
    let packages = lock
        .get("package")
        .and_then(toml::Value::as_array)
        .context("Missing lockfile packages")?;
    for package in packages {
        if let Some(source) = package.get("source").and_then(toml::Value::as_str) {
            let name = package["name"]
                .as_str()
                .context("Missing locked package name")?;
            ensure!(
                !name.starts_with("makepad-"),
                "{name} must use a local path under packages/makepad, not {source}"
            );
            let version = package["version"]
                .as_str()
                .context("Missing locked package version")?;
            checksums.insert(
                (name, version, source),
                package.get("checksum").and_then(toml::Value::as_str),
            );
        }
    }
    Ok(checksums)
}

struct CargoQueries<'a> {
    checksums: Checksums<'a>,
    trees: BTreeMap<&'static str, FeatureTree>,
}
impl<'a> CargoQueries<'a> {
    fn new(lock: &'a toml::Value) -> Result<Self> {
        Ok(Self {
            checksums: checksums(lock)?,
            trees: BTreeMap::new(),
        })
    }

    fn fingerprints(
        &mut self,
        root: &Path,
        all: &[String],
        target: &str,
    ) -> Result<BTreeMap<ComponentId, String>> {
        let data = metadata(root, target)?;
        let graph = CargoGraph::new(&data, &self.checksums)?;
        let mut inputs = BTreeMap::new();
        for id in supported(target) {
            let resolved = if let Some(name) = rust_package(id) {
                let tree = match self.trees.entry(name) {
                    std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        entry.insert(cargo_features(root, name)?)
                    }
                };
                Some(graph.resolve_features(tree)?)
            } else {
                None
            };
            let (paths, context) =
                component_inputs(root, all, &graph, target, id, resolved.as_ref())?;
            inputs.insert(id, fingerprint(root, &paths, &context)?);
        }
        bind_mac_cohort(target, &mut inputs);
        Ok(inputs)
    }
}

struct CargoGraph<'a> {
    packages: BTreeMap<&'a str, &'a Value>,
    nodes: BTreeMap<&'a str, &'a Value>,
    versions: BTreeMap<(&'a str, &'a str), Option<&'a str>>,
    checksums: &'a Checksums<'a>,
}
impl<'a> CargoGraph<'a> {
    fn new(metadata: &'a Value, checksums: &'a Checksums<'a>) -> Result<Self> {
        let mut packages = BTreeMap::new();
        let mut versions = BTreeMap::new();
        for package in metadata["packages"]
            .as_array()
            .context("Missing Cargo packages")?
        {
            let id = package["id"].as_str().context("Missing Cargo ID")?;
            packages.insert(id, package);
            if let (Some(name), Some(version)) =
                (package["name"].as_str(), package["version"].as_str())
            {
                versions
                    .entry((name, version))
                    .and_modify(|v| *v = None)
                    .or_insert(Some(id));
            }
        }
        let mut nodes = BTreeMap::new();
        for node in metadata["resolve"]["nodes"]
            .as_array()
            .context("Missing Cargo graph")?
        {
            nodes.insert(node["id"].as_str().context("Missing Cargo node ID")?, node);
        }
        Ok(Self {
            packages,
            nodes,
            versions,
            checksums,
        })
    }

    fn resolve_features<'t>(&self, tree: &'t FeatureTree) -> Result<BTreeMap<&'a str, &'t Value>> {
        let mut resolved = BTreeMap::new();
        for ((name, version), features) in tree {
            // Packages for other platforms are absent. Never guess a source
            // when the same name and version occur twice on this target.
            if let Some(id) = self.versions.get(&(name.as_str(), version.as_str())) {
                let id = id.with_context(|| {
                    format!("Ambiguous standalone Cargo package {name}@{version}")
                })?;
                resolved.insert(id, features);
            }
        }
        ensure!(!resolved.is_empty(), "Empty standalone Cargo closure");
        Ok(resolved)
    }
}

fn closure<'a>(
    graph: &CargoGraph<'a>,
    name: &str,
    development: bool,
) -> Result<Vec<(&'a Value, &'a Value)>> {
    let roots: Vec<_> = graph
        .packages
        .values()
        .filter(|p| p["name"] == name && p["source"].is_null())
        .collect();
    ensure!(roots.len() == 1, "Ambiguous Cargo root {name}");
    let mut pending = vec![roots[0]["id"].as_str().context("Missing Cargo ID")?];
    let mut seen = BTreeSet::new();
    let mut result = Vec::new();
    while let Some(id) = pending.pop() {
        if !seen.insert(id) {
            continue;
        }
        let package = *graph.packages.get(id).context("Missing resolved package")?;
        let node = *graph.nodes.get(id).context("Missing resolved node")?;
        for dependency in node["deps"]
            .as_array()
            .context("Missing dependency edges")?
        {
            let kinds = dependency["dep_kinds"]
                .as_array()
                .context("Missing dependency kinds")?;
            ensure!(!kinds.is_empty(), "Ambiguous dependency kind");
            if kinds.iter().any(|k| {
                development || k["kind"].is_null() || k["kind"] == "normal" || k["kind"] == "build"
            }) {
                pending.push(
                    dependency["pkg"]
                        .as_str()
                        .context("Missing dependency ID")?,
                );
            }
        }
        result.push((package, node));
    }
    result.sort_by_key(|(package, _)| package["id"].as_str().unwrap_or_default());
    Ok(result)
}
fn within(path: &str, directory: &str) -> bool {
    path == directory
        || path
            .strip_prefix(directory)
            .is_some_and(|suffix| suffix.starts_with('/'))
}
fn metadata(root: &Path, target: &str) -> Result<Value> {
    let out = common::host_cargo()?
        .args([
            "metadata",
            "--locked",
            "--format-version",
            "1",
            "--filter-platform",
            triple(target)?,
        ])
        .current_dir(root)
        .output()?;
    ensure!(
        out.status.success(),
        "Cargo graph unavailable: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(serde_json::from_slice(&out.stdout)?)
}
fn rust_package(id: ComponentId) -> Option<&'static str> {
    match id {
        ComponentId::App => Some("psess-gui"),
        ComponentId::Daemon => Some("psess-daemon"),
        _ => None,
    }
}

/// Cargo metadata is workspace-wide; Cargo tree selects the actual standalone
/// invocation, so app-only feature unification cannot invalidate the daemon.
/// The tree spans every platform: with one `--target`, build dependencies follow
/// the host's cfg (a Windows host adds `winreg` under `embed-resource`), so the
/// Linux planner and the native builder would disagree. The target-filtered
/// metadata graph still selects which packages count for this target.
fn cargo_features(root: &Path, package: &str) -> Result<FeatureTree> {
    let output = common::host_cargo()?
        .args([
            "tree",
            "--locked",
            "--target",
            "all",
            "-p",
            package,
            "--edges",
            "normal,build",
            "--prefix",
            "none",
            "--format",
            "{p}\t{f}",
        ])
        .current_dir(root)
        .output()?;
    ensure!(
        output.status.success(),
        "Standalone Cargo closure unavailable: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut resolved: BTreeMap<(&str, &str), BTreeSet<&str>> = BTreeMap::new();
    for line in std::str::from_utf8(&output.stdout)?
        .lines()
        .filter(|line| !line.is_empty())
    {
        let line = line.strip_suffix(" (*)").unwrap_or(line);
        let (display, features) = line
            .split_once('\t')
            .context("Unrecognized Cargo tree output")?;
        let (name, version) = display
            .split_once(" v")
            .context("Cargo tree lacks package version")?;
        let name = name
            .split_whitespace()
            .next()
            .context("Cargo tree lacks package name")?;
        let version = version
            .split_whitespace()
            .next()
            .context("Cargo tree lacks package version")?;
        resolved
            .entry((name, version))
            .or_default()
            .extend(features.split(',').filter(|feature| !feature.is_empty()));
    }
    Ok(resolved
        .into_iter()
        .map(|((name, version), features)| ((name.into(), version.into()), json!(features)))
        .collect())
}
// Cargo filters target-specific dependencies, but these wasm-only modules live
// inside crates also compiled on native targets. The daemon's HTTP API is native.
fn browser_module(path: &str) -> bool {
    matches!(
        path,
        "packages/client/src/transport/browser.rs"
            | "packages/gui-platform/src/web.rs"
            | "packages/gui-platform/src/webview/web.rs"
    ) || within(path, "packages/makepad/makepad-platform/src/os/web")
}

fn ios_only(path: &str) -> bool {
    path.starts_with("packages/gui-platform/ios/")
        || path.starts_with("packages/gui-platform/src/ios/")
        || path.starts_with("packages/makepad/makepad-platform/src/os/apple/ios/")
        || path.starts_with("packaging/ios/")
}

/// Source files and locked dependency identities of one Cargo root's closure.
fn crate_inputs(
    root: &Path,
    all: &[String],
    graph: &CargoGraph<'_>,
    root_name: &str,
    resolved: Option<&BTreeMap<&str, &Value>>,
    selected: &mut BTreeSet<String>,
) -> Result<Vec<Value>> {
    let mut dependencies = Vec::new();
    for (package, node) in closure(graph, root_name, false)? {
        let package_id = package["id"].as_str().context("Missing package ID")?;
        if resolved.is_some_and(|features| !features.contains_key(package_id)) {
            continue;
        }
        let features = resolved
            .and_then(|features| features.get(package_id).copied())
            .unwrap_or(&node["features"]);
        if package["source"].is_null() {
            // Windows canonical paths carry a verbatim prefix that Cargo
            // metadata omits; compare both in canonical form.
            let directory = Path::new(
                package["manifest_path"]
                    .as_str()
                    .context("Missing manifest path")?,
            )
            .parent()
            .context("Missing crate directory")?
            .canonicalize()?;
            let relative = directory
                .strip_prefix(root)
                .context("Path dependency outside repository")?
                .to_str()
                .context("Non-UTF8 crate path")?
                .replace('\\', "/");
            selected.extend(
                all.iter()
                    .filter(|p| {
                        within(p, &relative)
                            && !documentation(p)
                            && !browser_module(p)
                            && !within(p, "packages/tailnet/native")
                    })
                    .cloned(),
            );
            dependencies.push(json!({"path":relative,"name":package["name"],"features":features}));
        } else {
            let name = package["name"].as_str().context("Missing package name")?;
            let version = package["version"]
                .as_str()
                .context("Missing package version")?;
            let source = package["source"]
                .as_str()
                .context("Missing package source")?;
            let checksum = graph
                .checksums
                .get(&(name, version, source))
                .context("Resolved dependency missing from lockfile")?;
            ensure!(
                !source.starts_with("registry+") || checksum.is_some(),
                "Registry dependency has no checksum"
            );
            dependencies.push(json!({"name":name,"version":version,"source":source,"checksum":checksum,"features":features}));
        }
    }
    Ok(dependencies)
}
fn component_inputs(
    root: &Path,
    all: &[String],
    graph: &CargoGraph<'_>,
    target: &str,
    id: ComponentId,
    resolved: Option<&BTreeMap<&str, &Value>>,
) -> Result<(BTreeSet<String>, Value)> {
    let mut selected = BTreeSet::new();
    let package = rust_package(id);
    let rust_component = package.is_some();
    let dependencies = match package {
        Some(name) => crate_inputs(root, all, graph, name, resolved, &mut selected)?,
        None => Vec::new(),
    };
    for path in all {
        if documentation(path)
            || [
                "packaging/release.json",
                "packaging/android/version.properties",
                "Cargo.lock",
            ]
            .contains(&path.as_str())
        {
            continue;
        }
        // Go never compiles *_test.go into shipped libraries or executables.
        if !rust_component && path.ends_with("_test.go") {
            continue;
        }
        let global = (rust_component
            && (path == "Cargo.toml"
                || path.starts_with(".cargo/")
                || path.starts_with("rust-toolchain")))
            || path == ".tool-versions"
            || path.starts_with(".github/actions/setup-")
            || path == ".github/workflows/desktop-release.yml"
            || path.starts_with("xtask/src/components/")
            || path.starts_with("xtask/src/cross_tools/")
            || [
                "xtask/Cargo.toml",
                "xtask/src/main.rs",
                "xtask/src/common.rs",
                "xtask/src/components.rs",
                "xtask/src/cross.rs",
                "xtask/src/cross_tools.rs",
                "xtask/src/notices.rs",
                "xtask/src/signing.rs",
                "LICENSE",
            ]
            .contains(&path.as_str())
            || (matches!(id, ComponentId::App | ComponentId::Daemon)
                && path == "xtask/src/build_cache.rs");
        let specific = match id {
            ComponentId::App => {
                ["xtask/src/gui.rs", "xtask/src/libraries.rs"].contains(&path.as_str())
                    || path == "packaging/desktop/icon.png"
                    || (target.starts_with("windows-")
                        && (path.starts_with("packaging/windows/")
                            || path == "packaging/desktop/icon.ico"))
                    || (target.starts_with("macos-")
                        && path.starts_with("packaging/desktop/macos/"))
                    || (target.starts_with("ios-") && path.starts_with("packaging/ios/"))
                    || path.starts_with("packaging/resource-")
                    || path.starts_with("packaging/native-")
                    || path.starts_with("packaging/cargo-notice-")
            }
            ComponentId::Daemon => {
                path == "xtask/src/build.rs"
                    || path == "xtask/src/libraries.rs"
                    || path.starts_with("skills/")
                    || path.starts_with("packaging/cargo-notice-")
            }
            ComponentId::Tailnet => {
                within(path, "packages/tailnet/native")
                    || path == "xtask/src/tailnet.rs"
                    || ((target.starts_with("android-") || target.starts_with("ios-"))
                        && path == "xtask/src/gui.rs")
                    || (target.starts_with("ios-")
                        && path == "packages/gui-platform/ios/Info.plist")
            }
            ComponentId::UpdateHelper => {
                within(path, "packages/app-updater") || path == "xtask/src/app_updater.rs"
            }
        };
        // Unknown repository build inputs cannot silently reuse any component.
        let known = [
            "packages/",
            "plugin-examples/",
            "packaging/",
            "skills/",
            "xtask/",
            ".github/",
            "docker/",
            "scripts/",
            "fastlane/",
            "test/",
            "tests/",
        ]
        .iter()
        .any(|prefix| path.starts_with(prefix));
        let unknown = (!known
            && !["Cargo.toml", ".tool-versions", "LICENSE"].contains(&path.as_str())
            && !path.starts_with('.'))
            || path.starts_with("scripts/");
        if global || specific || unknown {
            selected.insert(path.clone());
        }
    }
    if !target.starts_with("ios-") {
        selected.retain(|path| !ios_only(path));
    }
    // Native toolchain selectors are pinned in the recipe/config files above. Runtime
    // source/version stamps are intentionally omitted: reuse retains the original stamps.
    let environment: BTreeMap<_, _> = std::env::vars()
        .filter(|(name, value)| {
            rust_component
                && !value.is_empty()
                && ([
                    "RUSTFLAGS",
                    "CARGO_ENCODED_RUSTFLAGS",
                    "CC",
                    "CXX",
                    "MACOSX_DEPLOYMENT_TARGET",
                    "MAKEPAD",
                    "LIBGHOSTTY_VT_SYS_CPU",
                    "LIBGHOSTTY_VT_SYS_OPTIMIZE",
                ]
                .contains(&name.as_str())
                    || name.starts_with("CARGO_PROFILE_RELEASE_")
                    || (name.starts_with("CARGO_TARGET_") && name.ends_with("_LINKER")))
        })
        .collect();
    let mut context = json!({"target":target,"triple":triple(target)?,"component":id,"abi":id.initial_abi_version(),"profile":"release","dependencies":dependencies,"environment":environment,"nativeRelease":true,"channel":release::channel(&release::version(&common::version()?)?),"repository":release::REPOSITORY});
    if id == ComponentId::Daemon {
        // Invalidate older layouts, including builds that could copy an
        // untracked checkout-local browser bundle without fingerprinting it.
        context["runtimeLayout"] = json!(2);
    }
    Ok((selected, context))
}
fn package_path(platform: &str, path: &str) -> bool {
    if within(path, "packages/makepad/android") {
        return platform == "android";
    }
    let Some(relative) = path.strip_prefix("packaging/") else {
        return false;
    };
    let directory = relative.split('/').next().unwrap_or_default();
    if ["linux", "windows", "macos", "android", "ios"].contains(&directory) {
        return directory == platform;
    }
    if relative.starts_with("desktop/") {
        if !["linux", "windows", "macos"].contains(&platform) {
            return false;
        }
        if relative == "desktop/installer.nsi" || relative == "desktop/icon.ico" {
            return platform == "windows";
        }
        if relative == "desktop/entitlements.plist" || relative.starts_with("desktop/macos/") {
            return platform == "macos";
        }
        if relative.ends_with(".metainfo.xml") {
            return platform == "linux";
        }
    }
    true
}
fn package_hash(root: &Path, all: &[String], target: &str) -> Result<String> {
    let platform = release::target(target)?.platform;
    let selected = all
        .iter()
        .filter(|p| {
            !documentation(p)
                && **p != "packaging/release.json"
                && **p != "packaging/android/version.properties"
                && (package_path(platform, p)
                    || [
                        "xtask/Cargo.toml",
                        "xtask/src/components.rs",
                        "xtask/src/components/build.rs",
                        "xtask/src/common.rs",
                        "xtask/src/package.rs",
                        "xtask/src/assets.rs",
                        "xtask/src/signing.rs",
                    ]
                    .contains(&p.as_str()))
        })
        .cloned()
        .collect();
    fingerprint(root, &selected, &json!({"target":target,"packageSchema":1}))
}
pub(crate) fn decide(
    target: &str,
    inputs: BTreeMap<ComponentId, String>,
    package_input_hash: String,
    prior: Option<&psess_protocol::components::TargetInventory>,
    prior_package_hash: Option<&str>,
) -> Result<TargetPlan> {
    let atomic_groups = components::required_atomic_groups(target)?;
    let mut build = BTreeSet::new();
    let mut reuse = BTreeMap::new();
    for (id, hash) in &inputs {
        match prior.and_then(|p| p.components.get(id)) {
            Some(reference)
                if reference.identity.input_hash == *hash
                    && reference.identity.abi_version == id.initial_abi_version() =>
            {
                reuse.insert(*id, reference.clone());
            }
            _ => {
                build.insert(*id);
            }
        }
    }
    if target.starts_with("macos-")
        && (build.contains(&ComponentId::App) || build.contains(&ComponentId::Tailnet))
    {
        for id in [ComponentId::App, ComponentId::Tailnet] {
            build.insert(id);
            reuse.remove(&id);
        }
    }
    if target.starts_with("ios-") && build.contains(&ComponentId::Tailnet) {
        build.insert(ComponentId::App);
        reuse.remove(&ComponentId::App);
    }
    let packages = prior.map(|p| p.packages.clone()).unwrap_or_default();
    let atomic_change =
        !atomic_groups.is_empty() && atomic_groups.iter().flatten().any(|id| build.contains(id));
    // A package bundles exact component images, so a rebuilt image makes every
    // package that contains it stale even when the packaging inputs are unchanged.
    let bundled_change = packages
        .iter()
        .any(|package| package.components.keys().any(|id| build.contains(id)));
    let package = packages.is_empty()
        || prior_package_hash != Some(package_input_hash.as_str())
        || atomic_change
        || bundled_change;
    Ok(TargetPlan {
        target: target.into(),
        build: build.into_iter().collect(),
        reuse,
        inputs,
        package,
        package_input_hash,
        atomic_groups,
        packages,
    })
}
pub(crate) fn create(
    targets: &[String],
    prior: Option<&ReleaseInventory>,
    package_hashes: &BTreeMap<String, String>,
) -> Result<Plan> {
    let root = common::root()?.canonicalize()?;
    let all = files(&root)?;
    let version = common::version()?;
    let parsed = release::version(&version)?;
    let source_sha = release::var(
        "SOURCE_SHA",
        String::from_utf8(command(&root, &["rev-parse", "HEAD"])?)?.trim(),
    );
    let mut plans = Vec::new();
    let lock = lockfile(&root)?;
    let mut cargo = CargoQueries::new(&lock)?;
    for target in targets {
        let inputs = cargo.fingerprints(&root, &all, target)?;
        plans.push(decide(
            target,
            inputs,
            package_hash(&root, &all, target)?,
            prior.and_then(|p| p.targets.get(target)),
            package_hashes.get(target).map(String::as_str),
        )?);
    }
    let retained_targets = prior
        .map(|p| {
            p.targets
                .iter()
                .filter(|(target, _)| !targets.contains(target))
                .map(|(target, inventory)| (target.clone(), inventory.clone()))
                .collect()
        })
        .unwrap_or_default();
    let result = Plan {
        schema_version: 1,
        version,
        source_sha,
        channel: release::channel(&parsed).into(),
        no_changes: !plans.iter().any(TargetPlan::changed),
        targets: plans,
        retained_targets,
    };
    ensure!(
        result.no_changes || prior.is_none_or(|p| p.version != result.version),
        "Changed inputs require a new collection version; published component assets are immutable"
    );
    validate(&result)?;
    Ok(result)
}
pub(crate) fn validate_inputs(plan: &Plan, target: &TargetPlan) -> Result<()> {
    validate(plan)?;
    let root = common::root()?.canonicalize()?;
    let sha = String::from_utf8(command(&root, &["rev-parse", "HEAD"])?)?;
    ensure!(
        sha.trim() == plan.source_sha && common::version()? == plan.version,
        "Plan checkout/collection mismatch"
    );
    let all = files(&root)?;
    let lock = lockfile(&root)?;
    for (id, hash) in CargoQueries::new(&lock)?.fingerprints(&root, &all, &target.target)? {
        ensure!(
            target.inputs.get(&id) == Some(&hash),
            "Component build inputs changed: {id}"
        );
    }
    ensure!(
        package_hash(&root, &all, &target.target)? == target.package_input_hash,
        "Package inputs changed after planning"
    );
    release::remote::Origins::default().authenticate_reuse(target)
}
fn options(args: &[String]) -> Result<BTreeMap<String, String>> {
    let mut values = BTreeMap::new();
    let mut args = args.iter();
    while let Some(flag) = args.next() {
        let value = if flag == "--no-prior" {
            String::new()
        } else {
            args.next()
                .context("Every planner flag except --no-prior requires a value")?
                .clone()
        };
        ensure!(
            values.insert(flag.clone(), value).is_none(),
            "Duplicate planner option"
        );
    }
    Ok(values)
}
pub(crate) fn dispatch(command_name: &str, args: &[String]) -> Result<()> {
    let options = options(args)?;
    match command_name {
        "plan" => {
            ensure!(
                options
                    .keys()
                    .all(|k| ["--output", "--targets", "--prior-tag", "--no-prior"]
                        .contains(&k.as_str())),
                "Unknown component planner flag"
            );
            let targets = options
                .get("--targets")
                .map(|s| s.split(',').map(str::to_owned).collect())
                .unwrap_or_else(|| {
                    release::DEFAULT_TARGETS
                        .iter()
                        .map(|t| t.id())
                        .collect::<Vec<_>>()
                });
            ensure!(
                !(options.contains_key("--no-prior") && options.contains_key("--prior-tag")),
                "--no-prior and --prior-tag are mutually exclusive"
            );
            let (prior, hashes) = if options.contains_key("--no-prior") {
                (None, BTreeMap::new())
            } else {
                release::remote::prior_inventory(options.get("--prior-tag").map(String::as_str))?
            };
            let plan = create(&targets, prior.as_ref(), &hashes)?;
            let path = PathBuf::from(
                options
                    .get("--output")
                    .map(String::as_str)
                    .unwrap_or("artifacts/component-plan.json"),
            );
            common::write_json(&path, &serde_json::to_value(&plan)?)?;
            println!("{}", serde_json::to_string(&plan)?);
            Ok(())
        }
        "ci-plan" => ci_plan(&options),
        _ => bail!("Unknown planner command {command_name}"),
    }
}
fn ci_plan(options: &BTreeMap<String, String>) -> Result<()> {
    ensure!(
        options
            .keys()
            .all(|k| ["--base", "--output"].contains(&k.as_str())),
        "Unknown CI planner flag"
    );
    let root = common::root()?.canonicalize()?;
    let base = options.get("--base").map(String::as_str).unwrap_or("");
    let paths = if release::valid_sha(base) && base.bytes().any(|b| b != b'0') {
        command(&root, &["diff", "--name-only", "-z", base, "HEAD"])?
    } else {
        command(&root, &["ls-files", "-z"])?
    };
    let changed: BTreeSet<String> = paths
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| Ok(std::str::from_utf8(s)?.to_owned()))
        .collect::<Result<_>>()?;
    let output = ci_decisions(&root, &changed)?;
    if let Some(path) = options.get("--output") {
        common::write_json(Path::new(path), &output)?;
    }
    for (key, value) in output.as_object().unwrap() {
        println!(
            "{key}={}",
            value
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| value.to_string())
        );
    }
    Ok(())
}
fn ci_decisions(root: &Path, changed: &BTreeSet<String>) -> Result<Value> {
    let effective: BTreeSet<_> = changed
        .iter()
        .filter(|p| !documentation(p) && !browser_module(p) && !ios_only(p))
        .cloned()
        .collect();
    if effective.is_empty() {
        return Ok(
            json!({"packages":[],"rust":false,"tailnet":false,"helper":false,"abi":false,"gui":false,"native":false}),
        );
    }
    let graph = metadata(root, "linux-x64")?;
    let all: Vec<_> = files(root)?
        .into_iter()
        .chain(effective.iter().cloned())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    ci_decisions_for_inputs(root, &effective, &graph, &all)
}

fn ci_decisions_for_inputs(
    root: &Path,
    effective: &BTreeSet<String>,
    graph: &Value,
    all: &[String],
) -> Result<Value> {
    let global = effective.iter().any(|p| {
        [
            "Cargo.toml",
            "Cargo.lock",
            ".tool-versions",
            ".github/workflows/ci.yml",
        ]
        .contains(&p.as_str())
            || p.starts_with(".cargo/")
            || p.starts_with("rust-toolchain")
    });
    let lock = lockfile(root)?;
    let sums = checksums(&lock)?;
    let index = CargoGraph::new(graph, &sums)?;
    let mut packages = BTreeSet::new();
    for package in graph["packages"]
        .as_array()
        .context("Missing package metadata")?
        .iter()
        .filter(|p| {
            graph["workspace_members"]
                .as_array()
                .is_some_and(|members| members.contains(&p["id"]))
        })
    {
        let name = package["name"].as_str().context("Missing package name")?;
        let affected = global
            || closure(&index, name, true)?.iter().any(|(p, _)| {
                if !p["source"].is_null() {
                    return false;
                }
                Path::new(p["manifest_path"].as_str().unwrap_or_default())
                    .parent()
                    .and_then(|dir| dir.canonicalize().ok())
                    .and_then(|dir| dir.strip_prefix(root).ok().map(Path::to_path_buf))
                    .as_deref()
                    .and_then(Path::to_str)
                    .is_some_and(|dir| {
                        effective.iter().any(|path| {
                            within(path, &dir.replace('\\', "/"))
                                && !within(path, "packages/tailnet/native")
                        })
                    })
            });
        if affected {
            packages.insert(name.to_owned());
        }
    }
    let affects = |id| -> Result<bool> {
        let (paths, _) = component_inputs(root, all, &index, "linux-x64", id, None)?;
        Ok(
            (global && matches!(id, ComponentId::App | ComponentId::Daemon))
                || !paths.is_disjoint(effective),
        )
    };
    let ci_recipe = effective.contains(".github/workflows/ci.yml");
    let tailnet_inputs = affects(ComponentId::Tailnet)?;
    let helper_inputs = affects(ComponentId::UpdateHelper)?;
    let tailnet =
        tailnet_inputs || ci_recipe || effective.iter().any(|p| p.starts_with("packages/tailnet/"));
    let helper = helper_inputs
        || ci_recipe
        || effective.iter().any(|p| {
            p.starts_with("packages/app-updater/")
                || p.starts_with("packages/protocol/src/components")
        });
    let abi = tailnet
        || effective.iter().any(|p| {
            p.starts_with("packages/tailnet/src/")
                || p.starts_with("packages/protocol/src/components")
        });
    let gui = packages
        .iter()
        .any(|p| p.starts_with("psess-gui") && p != "psess-gui-web");
    let native = tailnet_inputs
        || helper_inputs
        || affects(ComponentId::App)?
        || affects(ComponentId::Daemon)?;
    Ok(
        json!({"packages":packages,"rust":!packages.is_empty(),"tailnet":tailnet,"helper":helper,"abi":abi,"gui":gui,"native":native}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use psess_protocol::components::{ArtifactRef, ComponentIdentity, TargetInventory};
    fn fixture() -> (BTreeMap<ComponentId, String>, TargetInventory) {
        let inputs: BTreeMap<_, _> = supported("linux-x64")
            .into_iter()
            .map(|id| (id, "a".repeat(64)))
            .collect();
        let identity = |id: ComponentId| ComponentIdentity {
            version: "0.13.26".into(),
            source_sha: "b".repeat(40),
            input_hash: inputs[&id].clone(),
            abi_version: id.initial_abi_version(),
        };
        let artifact = ArtifactRef {
            url:
                "https://github.com/emotionbug/Passession/releases/download/v0.13.26/archive.tar.gz"
                    .into(),
            sha256: "c".repeat(64),
            size: 10,
            format: "tar.gz".into(),
            origin_tag: "v0.13.26".into(),
        };
        let components = inputs
            .keys()
            .map(|id| {
                (
                    *id,
                    ComponentRef {
                        id: *id,
                        target: "linux-x64".into(),
                        identity: identity(*id),
                        artifact: artifact.clone(),
                        executable: "bin/image".into(),
                        executable_sha256: "d".repeat(64),
                        requires: BTreeMap::new(),
                    },
                )
            })
            .collect();
        let packages = vec![PackageRef {
            target: "linux-x64".into(),
            version: "0.13.26".into(),
            source_sha: "b".repeat(40),
            artifact,
            components: inputs.keys().map(|id| (*id, identity(*id))).collect(),
        }];
        (
            inputs,
            TargetInventory {
                components,
                packages,
                atomic_groups: vec![],
            },
        )
    }
    #[test]
    fn no_prior_planner_flag_needs_no_value() {
        let parsed = options(
            &[
                "--no-prior",
                "--targets",
                "windows-x64",
                "--output",
                "plan.json",
            ]
            .map(str::to_owned),
        )
        .unwrap();
        assert!(parsed.contains_key("--no-prior"));
        assert_eq!(parsed["--targets"], "windows-x64");
        assert!(options(&["--targets".to_owned()]).is_err());
        assert!(options(&["--no-prior".to_owned(), "--no-prior".to_owned()]).is_err());
    }

    #[test]
    fn selective_decisions_preserve_original_sources_and_packages() {
        let (inputs, prior) = fixture();
        let unchanged = decide(
            "linux-x64",
            inputs.clone(),
            "e".repeat(64),
            Some(&prior),
            Some(&"e".repeat(64)),
        )
        .unwrap();
        assert!(!unchanged.changed());
        assert_eq!(unchanged.reuse, prior.components);
        for id in [ComponentId::App, ComponentId::Daemon] {
            let mut changed = inputs.clone();
            changed.insert(id, "f".repeat(64));
            let plan = decide(
                "linux-x64",
                changed,
                "e".repeat(64),
                Some(&prior),
                Some(&"e".repeat(64)),
            )
            .unwrap();
            assert_eq!(plan.build, vec![id]);
            assert!(
                plan.package,
                "a rebuilt {id:?} makes the bundled package stale"
            );
            assert_eq!(plan.packages, prior.packages);
            for (id, reference) in plan.reuse {
                assert_eq!(reference, prior.components[&id]);
            }
        }
        // A package that does not bundle the rebuilt component stays as it is.
        let mut unbundled = prior.clone();
        unbundled.packages[0]
            .components
            .remove(&ComponentId::Daemon);
        let mut daemon_only = inputs.clone();
        daemon_only.insert(ComponentId::Daemon, "f".repeat(64));
        assert!(
            !decide(
                "linux-x64",
                daemon_only,
                "e".repeat(64),
                Some(&unbundled),
                Some(&"e".repeat(64)),
            )
            .unwrap()
            .package
        );
        let mut shared = inputs.clone();
        shared.insert(ComponentId::App, "f".repeat(64));
        shared.insert(ComponentId::Daemon, "f".repeat(64));
        assert_eq!(
            decide(
                "linux-x64",
                shared,
                "e".repeat(64),
                Some(&prior),
                Some(&"e".repeat(64))
            )
            .unwrap()
            .build,
            vec![ComponentId::App, ComponentId::Daemon]
        );
        let packaging = decide(
            "linux-x64",
            inputs.clone(),
            "f".repeat(64),
            Some(&prior),
            Some(&"e".repeat(64)),
        )
        .unwrap();
        assert!(packaging.package);
        assert!(packaging.build.is_empty());
        assert_eq!(
            decide("linux-x64", inputs, "e".repeat(64), None, None)
                .unwrap()
                .build
                .len(),
            4
        );
    }

    #[test]
    fn macos_rebuilds_linked_cohort_on_either_input_change_and_reuses_it_for_packaging() {
        let (raw, mut prior) = fixture();
        let target = "macos-arm64";
        let ids = [ComponentId::App, ComponentId::Tailnet];
        let mut inputs = raw.clone();
        bind_mac_cohort(target, &mut inputs);
        assert_ne!(inputs[&ids[0]], inputs[&ids[1]]);
        for (id, reference) in &mut prior.components {
            reference.identity.input_hash = inputs[id].clone();
        }
        let package_hash = "e".repeat(64);
        for id in ids {
            let mut changed = raw.clone();
            changed.insert(id, "f".repeat(64));
            bind_mac_cohort(target, &mut changed);
            assert!(ids.iter().all(|id| changed[id] != inputs[id]));
            let plan = decide(
                target,
                changed,
                package_hash.clone(),
                Some(&prior),
                Some(&package_hash),
            )
            .unwrap();
            assert_eq!(plan.build, ids);
            assert!(plan.package);
        }
        let plan = decide(
            target,
            inputs,
            "f".repeat(64),
            Some(&prior),
            Some(&package_hash),
        )
        .unwrap();
        assert!(plan.package);
        assert!(plan.build.is_empty());
        assert_eq!(plan.reuse, prior.components);
    }
    #[test]
    fn documentation_only_needs_no_cargo_or_native_tools() {
        let paths = BTreeSet::from(["README.md".into(), "docs/guide.txt".into()]);
        let plan = ci_decisions(Path::new("/nonexistent"), &paths).unwrap();
        assert_eq!(plan["packages"], json!([]));
        assert_eq!(plan["native"], false);
    }
    #[test]
    fn excluded_platform_sources_inside_native_crates_need_no_native_ci() {
        let paths = BTreeSet::from([
            "packages/gui-platform/ios/Share/Info.plist".into(),
            "packages/gui-platform/src/ios/native.rs".into(),
            "packages/makepad/makepad-platform/src/os/apple/ios/ios.rs".into(),
            "packaging/ios/Assets.xcassets/Icon.png".into(),
            "packages/client/src/transport/browser.rs".into(),
            "packages/gui-platform/src/web.rs".into(),
            "packages/gui-platform/src/webview/web.rs".into(),
            "packages/makepad/makepad-platform/src/os/web/web.js".into(),
        ]);
        let plan = ci_decisions(Path::new("/nonexistent"), &paths).unwrap();
        assert_eq!(plan["gui"], false);
        assert_eq!(plan["native"], false);
        assert_eq!(plan["packages"], json!([]));
    }
    #[test]
    fn rejects_external_makepad_even_on_another_target() {
        // CI on Linux must also catch registry or git dependencies gated on Android.
        for source in [
            "registry+https://example.org/index",
            "git+https://example.org/ui",
        ] {
            let lock = toml::toml! {
                [[package]]
                name = "makepad-android-state"
                version = "0.1.0"
                source = source
            };
            let error = checksums(&toml::Value::Table(lock)).unwrap_err();
            assert!(error.to_string().contains("makepad-android-state"));
        }
    }

    #[test]
    fn shared_feature_tree_resolves_only_unique_target_packages() {
        let lock = Checksums::new();
        let tree = FeatureTree::from([
            (("shared".into(), "1".into()), json!(["tls"])),
            (("windows".into(), "2".into()), json!(["api"])),
        ]);
        let mut data = json!({"packages":[{"name":"shared","version":"1","id":"local"}],"resolve":{"nodes":[]}});
        {
            let graph = CargoGraph::new(&data, &lock).unwrap();
            let resolved = graph.resolve_features(&tree).unwrap();
            assert_eq!(resolved["local"], &json!(["tls"]));
            assert_eq!(resolved.len(), 1);
        }
        data["packages"][0]["id"] = json!("registry");
        data["packages"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name":"windows","version":"2","id":"win"}));
        {
            let graph = CargoGraph::new(&data, &lock).unwrap();
            let resolved = graph.resolve_features(&tree).unwrap();
            assert_eq!(resolved["registry"], &json!(["tls"]));
            assert_eq!(resolved["win"], &json!(["api"]));
        }
        data["packages"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name":"shared","version":"1","id":"other"}));
        assert!(
            CargoGraph::new(&data, &lock)
                .unwrap()
                .resolve_features(&tree)
                .is_err()
        );
    }

    #[test]
    fn source_closure_fixtures_select_only_affected_artifacts() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let all = [
            "Cargo.toml",
            "packages/gui/src/main.rs",
            "packages/daemon/src/main.rs",
            "packages/client/src/lib.rs",
            "packages/tailnet/src/lib.rs",
            "packages/gui-web/src/lib.rs",
            "packages/browser/web/boot.js",
            "packages/client/src/transport/browser.rs",
            "packages/daemon/src/transport/http/web.rs",
            "packages/gui-platform/src/web.rs",
            "packages/makepad/makepad-platform/src/lib.rs",
            "packages/makepad/makepad-platform/src/os/web/web.js",
            "packages/makepad/android/java/dev/makepad/android/MakepadActivity.java",
            "packages/gui-platform/ios/Info.plist",
            "xtask/src/gui.rs",
            "xtask/src/gui/web.rs",
            "packages/tailnet/native/engine.go",
            "packages/tailnet/native/engine_test.go",
            "packages/app-updater/main.go",
            "packages/app-updater/main_test.go",
            "skills/help/SKILL.md",
            "packaging/linux/control",
            "docs/guide.md",
        ]
        .map(str::to_owned)
        .to_vec();
        for path in &all {
            fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
            fs::write(
                root.join(path),
                if path == "Cargo.toml" {
                    "[workspace.package]\nversion='0.13.26'\n"
                } else {
                    "original"
                },
            )
            .unwrap();
        }
        fs::write(root.join("Cargo.lock"), "version=4\npackage=[]\n").unwrap();
        let graph = json!({"packages":[
            {"id":"gui","name":"psess-gui","source":null,"manifest_path":root.join("packages/gui/Cargo.toml")},
            {"id":"daemon","name":"psess-daemon","source":null,"manifest_path":root.join("packages/daemon/Cargo.toml")},
            {"id":"client","name":"psess-client","source":null,"manifest_path":root.join("packages/client/Cargo.toml")},
            {"id":"tailnet","name":"psess-tailnet","source":null,"manifest_path":root.join("packages/tailnet/Cargo.toml")},
            {"id":"platform","name":"psess-gui-platform","source":null,"manifest_path":root.join("packages/gui-platform/Cargo.toml")},
            {"id":"makepad","name":"makepad-platform","source":null,"manifest_path":root.join("packages/makepad/makepad-platform/Cargo.toml")},
            {"id":"web","name":"psess-gui-web","source":null,"manifest_path":root.join("packages/gui-web/Cargo.toml")},
            {"id":"browser","name":"psess-browser","source":null,"manifest_path":root.join("packages/browser/Cargo.toml")}
        ],"workspace_members":["gui","daemon","client","tailnet","platform","web","browser"],"resolve":{"nodes":[
            {"id":"gui","features":[],"deps":[{"pkg":"client","dep_kinds":[{"kind":null}]},{"pkg":"platform","dep_kinds":[{"kind":null}]}]},
            {"id":"daemon","features":[],"deps":[{"pkg":"client","dep_kinds":[{"kind":"build"}]}]},
            {"id":"client","features":[],"deps":[{"pkg":"tailnet","dep_kinds":[{"kind":null}]}]},
            {"id":"tailnet","features":[],"deps":[]},
            {"id":"platform","features":[],"deps":[{"pkg":"makepad","dep_kinds":[{"kind":null}]}]},
            {"id":"makepad","features":[],"deps":[]},
            {"id":"web","features":[],"deps":[]},
            {"id":"browser","features":[],"deps":[]}
        ]}});
        let lock = lockfile(root).unwrap();
        let sums = checksums(&lock).unwrap();
        let index = CargoGraph::new(&graph, &sums).unwrap();
        let hashes = |target: &str| {
            supported(target)
                .into_iter()
                .map(|id| {
                    let (paths, context) =
                        component_inputs(root, &all, &index, target, id, None).unwrap();
                    (id, fingerprint(root, &paths, &context).unwrap())
                })
                .collect::<BTreeMap<_, _>>()
        };
        let before = hashes("linux-x64");
        let package_before = package_hash(root, &all, "linux-x64").unwrap();
        for (path, expected) in [
            ("docs/guide.md", vec![]),
            ("Cargo.toml", vec![ComponentId::App, ComponentId::Daemon]),
            (
                "packages/tailnet/native/engine.go",
                vec![ComponentId::Tailnet],
            ),
            ("packages/tailnet/native/engine_test.go", vec![]),
            (
                "packages/app-updater/main.go",
                vec![ComponentId::UpdateHelper],
            ),
            ("packages/app-updater/main_test.go", vec![]),
            ("packages/gui/src/main.rs", vec![ComponentId::App]),
            ("packages/gui-web/src/lib.rs", vec![]),
            ("packages/browser/web/boot.js", vec![]),
            ("packages/client/src/transport/browser.rs", vec![]),
            ("packages/gui-platform/src/web.rs", vec![]),
            (
                "packages/makepad/makepad-platform/src/lib.rs",
                vec![ComponentId::App],
            ),
            (
                "packages/makepad/makepad-platform/src/os/web/web.js",
                vec![],
            ),
            ("xtask/src/gui/web.rs", vec![]),
            (
                "packages/daemon/src/transport/http/web.rs",
                vec![ComponentId::Daemon],
            ),
            ("packages/daemon/src/main.rs", vec![ComponentId::Daemon]),
            (
                "packages/client/src/lib.rs",
                vec![ComponentId::App, ComponentId::Daemon],
            ),
            ("skills/help/SKILL.md", vec![ComponentId::Daemon]),
            ("packaging/linux/control", vec![]),
        ] {
            let original = fs::read(root.join(path)).unwrap();
            fs::write(root.join(path), "changed").unwrap();
            let changed: Vec<_> = hashes("linux-x64")
                .into_iter()
                .filter(|(id, hash)| before[id] != *hash)
                .map(|(id, _)| id)
                .collect();
            assert_eq!(changed, expected, "{path}");
            assert_eq!(
                package_hash(root, &all, "linux-x64").unwrap() != package_before,
                path.starts_with("packaging/")
            );
            fs::write(root.join(path), original).unwrap();
        }
        for target in ["linux-x64", "android-arm64", "ios-arm64"] {
            let before = hashes(target);
            let java =
                root.join("packages/makepad/android/java/dev/makepad/android/MakepadActivity.java");
            let package_before = package_hash(root, &all, target).unwrap();
            fs::write(&java, "changed Java bridge").unwrap();
            assert_eq!(
                hashes(target),
                before,
                "{target}: Java is compiled by Gradle"
            );
            assert_eq!(
                package_hash(root, &all, target).unwrap() != package_before,
                target == "android-arm64",
                "{target}: Android Java bridge"
            );
            fs::write(java, "original").unwrap();
            for path in ["xtask/src/gui.rs", "packages/gui-platform/ios/Info.plist"] {
                let original = fs::read(root.join(path)).unwrap();
                fs::write(root.join(path), "changed mobile recipe").unwrap();
                let changed: Vec<_> = hashes(target)
                    .into_iter()
                    .filter(|(id, hash)| before[id] != *hash)
                    .map(|(id, _)| id)
                    .collect();
                let tailnet = target.starts_with("ios-")
                    || (target.starts_with("android-") && path == "xtask/src/gui.rs");
                let expected = if tailnet {
                    vec![ComponentId::App, ComponentId::Tailnet]
                } else if path == "xtask/src/gui.rs" {
                    vec![ComponentId::App]
                } else {
                    vec![]
                };
                assert_eq!(changed, expected, "{target}: {path}");
                fs::write(root.join(path), original).unwrap();
            }
        }
        for (path, tailnet, helper, native) in [
            ("packages/tailnet/native/engine.go", true, false, true),
            ("packages/tailnet/native/engine_test.go", true, false, false),
            ("packages/app-updater/main.go", false, true, true),
            ("packages/app-updater/main_test.go", false, true, false),
        ] {
            let changed = BTreeSet::from([path.to_owned()]);
            let plan = ci_decisions_for_inputs(root, &changed, &graph, &all).unwrap();
            assert_eq!(plan["packages"], json!([]), "{path}");
            assert_eq!(plan["rust"], false, "{path}");
            assert_eq!(plan["gui"], false, "{path}");
            assert_eq!(plan["tailnet"], tailnet, "{path}");
            assert_eq!(plan["helper"], helper, "{path}");
            assert_eq!(plan["abi"], tailnet, "{path}");
            assert_eq!(plan["native"], native, "{path}");
        }
        let changed = BTreeSet::from([
            "packages/gui-web/src/lib.rs".to_owned(),
            "packages/browser/web/boot.js".to_owned(),
        ]);
        let plan = ci_decisions_for_inputs(root, &changed, &graph, &all).unwrap();
        assert_eq!(plan["packages"], json!(["psess-browser", "psess-gui-web"]));
        assert_eq!(plan["gui"], false);
        assert_eq!(plan["native"], false);
        let changed = BTreeSet::from(["packages/tailnet/src/lib.rs".to_owned()]);
        let plan = ci_decisions_for_inputs(root, &changed, &graph, &all).unwrap();
        assert_eq!(
            plan["packages"],
            json!(["psess-client", "psess-daemon", "psess-gui", "psess-tailnet"])
        );
        assert_eq!(plan["rust"], true);
        assert_eq!(plan["gui"], true);
    }
}
