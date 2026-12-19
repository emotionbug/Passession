use super::integrity;
use super::*;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
    process::{Command, Stdio},
    thread,
    time::Duration,
};

fn repository() -> Result<()> {
    ensure!(
        var("GITHUB_REPOSITORY", REPOSITORY) == REPOSITORY,
        "Release operations are restricted to {REPOSITORY}; never use gh's upstream default"
    );
    Ok(())
}
fn gh(args: &[&str]) -> Result<Vec<u8>> {
    let out = Command::new("gh")
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .context("Running GitHub CLI")?;
    ensure!(
        out.status.success(),
        "gh {} failed ({})",
        args.first().unwrap_or(&""),
        out.status
    );
    Ok(out.stdout)
}
fn api(path: &str) -> Result<Value> {
    Ok(serde_json::from_slice(&gh(&["api", path])?)?)
}

// Ask gh to discard bodies and asset arrays before returning the tag list.
struct Releases(Vec<(String, u64, bool)>);

impl Releases {
    fn load() -> Result<Self> {
        let rows = gh(&[
            "api",
            &format!("repos/{REPOSITORY}/releases?per_page=100"),
            "--paginate",
            "--jq",
            "map([.tag_name, .id, .draft]) | @json",
        ])?;
        ensure!(!rows.is_empty(), "Missing releases response");
        let mut index = Vec::new();
        for page in serde_json::Deserializer::from_slice(&rows).into_iter::<Vec<_>>() {
            index.append(&mut page?);
        }
        Ok(Self(index))
    }

    fn prior(&self, current: &semver::Version) -> Option<&str> {
        self.0
            .iter()
            .filter(|(_, _, draft)| !draft)
            .filter_map(|(tag, _, _)| {
                let version = tag_version(tag).ok()?;
                (&version <= current && channel(&version) == channel(current))
                    .then_some((version, tag.as_str()))
            })
            .max_by(|a, b| a.0.cmp(&b.0))
            .map(|(_, tag)| tag)
    }

    fn lookup(&self, tag: &str) -> Result<Option<Value>> {
        let mut matches = self.0.iter().filter(|(name, _, _)| name == tag);
        let Some((_, id, _)) = matches.next() else {
            return Ok(None);
        };
        ensure!(matches.next().is_none(), "Ambiguous release tag {tag}");
        let release = api(&format!("repos/{REPOSITORY}/releases/{id}"))?;
        ensure!(
            release["id"] == *id && release["tag_name"] == tag,
            "Release identity changed for {tag}"
        );
        Ok(Some(release))
    }
}
fn upload(tag: &str, path: &Path) -> Result<()> {
    for attempt in 0..4 {
        let result = gh(&[
            "release",
            "upload",
            tag,
            path.to_str().context("Non-UTF8 upload path")?,
            "--clobber",
            "--repo",
            REPOSITORY,
        ]);
        if result.is_ok() {
            return Ok(());
        }
        if attempt == 3 {
            return result.map(|_| ());
        }
        thread::sleep(Duration::from_secs(2_u64.pow(attempt + 1)));
    }
    unreachable!()
}
fn asset<'a>(release: &'a Value, name: &str) -> Result<&'a Value> {
    let mut matches = release["assets"]
        .as_array()
        .context("Missing release assets")?
        .iter()
        .filter(|a| a["name"] == name);
    let asset = matches
        .next()
        .with_context(|| format!("Missing release asset {name}"))?;
    ensure!(matches.next().is_none(), "Duplicate release asset {name}");
    Ok(asset)
}
fn asset_bytes(asset: &Value) -> Result<Vec<u8>> {
    let id = asset["id"].as_u64().context("Invalid asset ID")?;
    gh(&[
        "api",
        &format!("repos/{REPOSITORY}/releases/assets/{id}"),
        "-H",
        "Accept: application/octet-stream",
    ])
}
fn download_asset(asset: &Value, path: &Path) -> Result<()> {
    let id = asset["id"].as_u64().context("Invalid asset ID")?;
    let output = fs::File::create(path)?;
    let status = Command::new("gh")
        .args([
            "api",
            &format!("repos/{REPOSITORY}/releases/assets/{id}"),
            "-H",
            "Accept: application/octet-stream",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::from(output))
        .stderr(Stdio::inherit())
        .status()?;
    ensure!(status.success(), "Release asset download failed");
    Ok(())
}
fn trusted_publisher(value: &Value, field: &str) -> Result<()> {
    let login = value[field]["login"]
        .as_str()
        .context("Missing release publisher")?;
    ensure!(
        login == "github-actions[bot]" || login == REPOSITORY.split('/').next().unwrap(),
        "Untrusted release publisher {login}"
    );
    Ok(())
}
fn trusted_asset_bytes(release: &Value, name: &str) -> Result<Vec<u8>> {
    let remote = asset(release, name)?;
    trusted_publisher(remote, "uploader")?;
    ensure!(
        remote["size"]
            .as_u64()
            .is_some_and(|n| n <= 4 * 1024 * 1024),
        "Oversized release metadata"
    );
    let bytes = asset_bytes(remote)?;
    ensure!(
        remote["size"] == bytes.len() as u64,
        "Release metadata size mismatch"
    );
    if let Some(digest) = remote["digest"].as_str() {
        use sha2::Digest;
        ensure!(
            digest == format!("sha256:{}", hex::encode(sha2::Sha256::digest(&bytes))),
            "Release metadata digest mismatch"
        );
    }
    Ok(bytes)
}
fn verify_remote_artifact(
    release: &Value,
    reference: &psess_protocol::components::ArtifactRef,
) -> Result<()> {
    let name = integrity::artifact_name(reference)?;
    let remote = asset(release, name)?;
    trusted_publisher(remote, "uploader")?;
    let download =
        |tag: &str| format!("https://github.com/{REPOSITORY}/releases/download/{tag}/{name}");
    // A draft serves its assets from an `untagged-…` path; publication moves
    // them to the tag path that the reference already names.
    let url_matches = if release["draft"] == true {
        let remote_url = remote["browser_download_url"].as_str().unwrap_or_default();
        release["tag_name"]
            .as_str()
            .is_some_and(|tag| reference.url == download(tag))
            && remote_url
                .strip_prefix(&format!(
                    "https://github.com/{REPOSITORY}/releases/download/untagged-"
                ))
                .and_then(|rest| rest.split_once('/'))
                .is_some_and(|(_, asset_name)| asset_name == name)
    } else {
        remote["browser_download_url"] == reference.url
    };
    ensure!(
        remote["size"] == reference.size && url_matches,
        "Origin artifact identity mismatch"
    );
    if let Some(digest) = remote["digest"].as_str() {
        ensure!(
            digest == format!("sha256:{}", reference.sha256),
            "Origin artifact SHA-256 mismatch"
        );
    } else {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("artifact");
        download_asset(remote, &path)?;
        ensure!(
            fs::metadata(&path)?.len() == reference.size
                && common::sha256_file(&path)? == reference.sha256,
            "Downloaded origin artifact hash mismatch"
        );
    }
    Ok(())
}

fn verify_origin_once<'a>(
    release: &Value,
    reference: &'a psess_protocol::components::ArtifactRef,
    checked: &mut BTreeMap<&'a str, &'a psess_protocol::components::ArtifactRef>,
) -> Result<()> {
    if let Some(previous) = checked.get(reference.url.as_str()) {
        ensure!(
            *previous == reference,
            "Conflicting references to one release asset"
        );
    } else {
        verify_remote_artifact(release, reference)?;
        checked.insert(&reference.url, reference);
    }
    Ok(())
}

/// Shared across the targets of one read-only verification, never across
/// commands or a publication. Only fully verified origins enter the cache.
#[derive(Default)]
pub(crate) struct Origins {
    releases: Option<Releases>,
    inventories: BTreeMap<String, psess_protocol::components::ReleaseInventory>,
    package_inputs: BTreeMap<String, BTreeMap<String, Option<String>>>,
}

impl Origins {
    fn verify(&mut self, tag: &str, visiting: &mut BTreeSet<String>) -> Result<()> {
        if !self.inventories.contains_key(tag) {
            self.load(tag, visiting)?;
        }
        Ok(())
    }

    fn load(&mut self, tag: &str, visiting: &mut BTreeSet<String>) -> Result<(Value, Vec<u8>)> {
        use psess_protocol::components;
        use sha2::Digest;
        ensure!(
            visiting.len() < 32 && visiting.insert(tag.into()),
            "Cyclic or excessive component origin chain"
        );
        if self.releases.is_none() {
            self.releases = Some(Releases::load()?);
        }
        let release = self
            .releases
            .as_ref()
            .unwrap()
            .lookup(tag)?
            .context("Pinned origin release is missing")?;
        ensure!(
            release["draft"] == false && release["tag_name"] == tag,
            "Origin release is not published"
        );
        trusted_publisher(&release, "author")?;
        let version = tag_version(tag)?;
        let channel = channel(&version);
        let name = format!("components-{channel}.json");
        let bytes = trusted_asset_bytes(&release, &name)?;
        let inventory = components::parse_inventory(&bytes, REPOSITORY)?;
        ensure!(
            inventory.version == version.to_string()
                && release["target_commitish"] == inventory.source_sha,
            "Collection source does not match origin release"
        );
        let provenance: Value = serde_json::from_slice(&trusted_asset_bytes(
            &release,
            &format!("provenance-components-{channel}.json"),
        )?)?;
        ensure!(
            provenance["schemaVersion"] == 2
                && provenance["workflow"] == WORKFLOW
                && provenance["version"] == inventory.version
                && provenance["sourceSha"] == inventory.source_sha
                && provenance["channel"] == inventory.channel,
            "Invalid collection provenance"
        );
        ensure!(
            provenance["inventory"]["name"] == name
                && provenance["inventory"]["size"] == bytes.len() as u64
                && provenance["inventory"]["sha256"] == hex::encode(sha2::Sha256::digest(&bytes)),
            "Collection inventory hash mismatch"
        );
        let run = provenance["runId"]
            .as_str()
            .context("Missing collection provenance run")?;
        ensure!(numeric_id(run), "Invalid collection run");
        let workflow = api(&format!("repos/{REPOSITORY}/actions/runs/{run}"))?;
        ensure!(
            workflow["path"] == WORKFLOW
                && workflow["event"] == "workflow_dispatch"
                && workflow["status"] == "completed"
                && workflow["conclusion"] == "success"
                && workflow["head_repository"]["full_name"] == REPOSITORY,
            "Origin was not produced by a successful canonical release workflow"
        );
        let mut checked_runs = BTreeSet::from([run.to_owned()]);
        let mut inputs = BTreeMap::new();
        for (target, hash) in provenance["targets"]
            .as_object()
            .context("Missing provenance targets")?
        {
            super::target(target)?;
            let record_bytes = trusted_asset_bytes(&release, &format!("provenance-{target}.json"))?;
            ensure!(
                hash.as_str() == Some(hex::encode(sha2::Sha256::digest(&record_bytes)).as_str()),
                "Target provenance digest mismatch"
            );
            let record: Value = serde_json::from_slice(&record_bytes)?;
            ensure!(
                record["schemaVersion"] == 2
                    && record["workflow"] == WORKFLOW
                    && record["sha"] == inventory.source_sha
                    && record["version"] == inventory.version
                    && record["target"] == *target,
                "Target provenance collection mismatch"
            );
            let source_tag = record["sourceTag"]
                .as_str()
                .context("Missing target source tag")?;
            ensure!(
                tag_version(source_tag)?.to_string() == inventory.version
                    && record["channel"] == inventory.channel,
                "Target source tag/channel mismatch"
            );
            let target_run = record["runId"]
                .as_str()
                .context("Missing target build run")?;
            ensure!(numeric_id(target_run), "Invalid target build run");
            if checked_runs.insert(target_run.into()) {
                let workflow = api(&format!("repos/{REPOSITORY}/actions/runs/{target_run}"))?;
                ensure!(
                    workflow["path"] == WORKFLOW
                        && workflow["event"] == "workflow_dispatch"
                        && workflow["status"] == "completed"
                        && workflow["head_repository"]["full_name"] == REPOSITORY,
                    "Recovered target came from a noncanonical workflow"
                );
            }
            let target_inventory = inventory
                .targets
                .get(target)
                .context("Provenance target outside inventory")?;
            ensure!(
                record["components"] == serde_json::to_value(&target_inventory.components)?
                    && record["packages"] == serde_json::to_value(&target_inventory.packages)?,
                "Target provenance component mismatch"
            );
            inputs.insert(
                target.clone(),
                record["plan"]["packageInputHash"]
                    .as_str()
                    .map(str::to_owned),
            );
        }
        let mut origins = BTreeSet::new();
        let mut checked = BTreeMap::new();
        for (target_id, target) in &inventory.targets {
            for reference in target
                .components
                .values()
                .map(|c| &c.artifact)
                .chain(target.packages.iter().map(|p| &p.artifact))
            {
                if reference.origin_tag == tag {
                    ensure!(
                        provenance["targets"].get(target_id).is_some(),
                        "Current-origin artifact has no authenticated target proof"
                    );
                    verify_origin_once(&release, reference, &mut checked)?;
                } else {
                    origins.insert(reference.origin_tag.as_str());
                }
            }
        }
        for origin in origins {
            self.verify(origin, visiting)?;
        }
        components::validate_inventory_provenance(&inventory, &self.inventories, REPOSITORY)?;
        visiting.remove(tag);
        self.package_inputs.insert(tag.into(), inputs);
        self.inventories.insert(tag.into(), inventory);
        Ok((release, bytes))
    }

    pub(crate) fn authenticate_reuse(
        &mut self,
        decision: &crate::components::plan::TargetPlan,
    ) -> Result<()> {
        for reference in decision
            .reuse
            .values()
            .map(|c| &c.artifact)
            .chain(decision.packages.iter().map(|p| &p.artifact))
        {
            self.verify(&reference.origin_tag, &mut BTreeSet::new())?;
        }
        for (id, reference) in &decision.reuse {
            ensure!(
                self.inventories
                    .get(&reference.artifact.origin_tag)
                    .and_then(|i| i.targets.get(&decision.target))
                    .and_then(|t| t.components.get(id))
                    == Some(reference),
                "Reused component differs from authenticated origin"
            );
        }
        for package in &decision.packages {
            ensure!(
                self.inventories
                    .get(&package.artifact.origin_tag)
                    .and_then(|i| i.targets.get(&decision.target))
                    .is_some_and(|t| t.packages.contains(package)),
                "Reused package differs from authenticated origin"
            );
        }
        Ok(())
    }
}

pub(crate) fn prior_inventory(
    explicit_tag: Option<&str>,
) -> Result<(
    Option<psess_protocol::components::ReleaseInventory>,
    BTreeMap<String, String>,
)> {
    repository()?;
    let current = version(&common::version()?)?;
    let releases = Releases::load()?;
    let Some(tag) = explicit_tag.or_else(|| releases.prior(&current)) else {
        return Ok((None, BTreeMap::new()));
    };
    let prior_version = tag_version(tag)?;
    ensure!(
        prior_version <= current && channel(&prior_version) == channel(&current),
        "Prior release is outside the collection channel/version"
    );
    let tag = tag.to_owned();
    let mut origins = Origins {
        releases: Some(releases),
        ..Origins::default()
    };
    origins.verify(&tag, &mut BTreeSet::new())?;
    let inventory = origins
        .inventories
        .remove(&tag)
        .context("Missing authenticated prior inventory")?;
    let mut hashes = BTreeMap::new();
    for (target, target_inventory) in &inventory.targets {
        let hash = if let Some(hash) = origins.package_inputs[&tag].get(target) {
            hash.as_ref()
        } else if let Some(package) = target_inventory.packages.first() {
            origins
                .package_inputs
                .get(&package.artifact.origin_tag)
                .and_then(|inputs| inputs.get(target))
                .and_then(Option::as_ref)
        } else {
            continue;
        }
        .context("Missing package fingerprint")?;
        psess_protocol::components::validate_sha256(hash)?;
        hashes.insert(target.clone(), hash.clone());
    }
    Ok((Some(inventory), hashes))
}
pub(crate) fn recovery_plan() -> Result<crate::components::plan::Plan> {
    repository()?;
    let run = required("RECOVERY_RUN_ID")?;
    ensure!(numeric_id(&run), "Exact recovery run required");
    let info = api(&format!("repos/{REPOSITORY}/actions/runs/{run}"))?;
    ensure!(
        info["path"] == WORKFLOW
            && info["event"] == "workflow_dispatch"
            && info["status"] == "completed"
            && info["head_repository"]["full_name"] == REPOSITORY,
        "Invalid recovery workflow"
    );
    let temporary = tempfile::tempdir()?;
    gh(&[
        "run",
        "download",
        &run,
        "--repo",
        REPOSITORY,
        "--name",
        "native-component-plan",
        "--dir",
        temporary.path().to_str().context("Invalid recovery path")?,
    ])?;
    let plan = crate::components::plan::read(&temporary.path().join("component-plan.json"))?;
    ensure!(
        plan.source_sha == required("SOURCE_SHA")? && plan.version == common::version()?,
        "Recovery plan source mismatch"
    );
    Ok(plan)
}
#[cfg(test)]
fn upload_ordered(
    dir: &Path,
    binaries: &BTreeSet<String>,
    retained: &BTreeSet<String>,
    feeds: &BTreeSet<String>,
    mut send: impl FnMut(&Path) -> Result<()>,
) -> Result<()> {
    for name in binaries.iter().chain(retained).chain(feeds) {
        send(&dir.join(name))?;
    }
    Ok(())
}
fn upload_immutable(tag: &str, release: &Value, path: &Path) -> Result<()> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .context("Invalid upload basename")?;
    let existing: Vec<_> = release["assets"]
        .as_array()
        .context("Missing release assets")?
        .iter()
        .filter(|a| a["name"] == name)
        .collect();
    ensure!(existing.len() <= 1, "Ambiguous immutable asset");
    if let Some(remote) = existing.first() {
        let temporary = tempfile::tempdir()?;
        let downloaded = temporary.path().join("asset");
        download_asset(remote, &downloaded)?;
        ensure!(
            common::sha256_file(path)? == common::sha256_file(&downloaded)?,
            "Refusing to replace immutable release asset {name}"
        );
        return Ok(());
    }
    gh(&[
        "release",
        "upload",
        tag,
        path.to_str().context("Invalid upload path")?,
        "--repo",
        REPOSITORY,
    ])?;
    Ok(())
}
fn upload_metadata(tag: &str, release: &Value, path: &Path) -> Result<()> {
    ensure!(
        path.extension()
            .is_some_and(|extension| extension == "json"),
        "Only draft metadata may be replaced"
    );
    if release["draft"] == true {
        upload(tag, path)
    } else {
        upload_immutable(tag, release, path)
    }
}
pub(super) fn publish() -> Result<()> {
    repository()?;
    let plan = integrity::component_plan()?;
    if plan.no_changes {
        println!("No component or package changes; no release published");
        return Ok(());
    }
    let tag = required("RELEASE_TAG")?;
    ensure!(
        tag == format!("v{}", plan.version)
            && plan.version == common::version()?
            && plan.source_sha == required("SOURCE_SHA")?,
        "Publication collection mismatch"
    );
    let run = required("GITHUB_RUN_ID")?;
    ensure!(numeric_id(&run), "Missing publication run identity");
    let ids = expected()?;
    let changed: BTreeSet<_> = plan
        .targets
        .iter()
        .filter(|t| t.changed())
        .map(|t| t.target.as_str())
        .collect();
    ensure!(
        ids.iter()
            .map(|id| id.target.as_str())
            .collect::<BTreeSet<_>>()
            == changed,
        "Expected targets do not match changed component plan"
    );
    let dir = directory()?;
    let mut binaries = BTreeSet::new();
    let mut metadata_files = BTreeSet::new();
    let mut provenance_hashes = BTreeMap::new();
    // Every immutable input and every reused origin is verified before mutation.
    let mut origins = Origins::default();
    let mut verified = BTreeMap::new();
    for id in &ids {
        let record = integrity::verify(&dir, id, &plan, &mut origins)?;
        let provenance_name = format!("provenance-{}.json", id.target);
        provenance_hashes.insert(id.target.clone(), record.provenance_hash);
        verified.insert(id.target.as_str(), record.inventory);
        metadata_files.insert(provenance_name);
        for name in record.names {
            if name.ends_with(".json") {
                metadata_files.insert(name);
            } else {
                binaries.insert(name);
            }
        }
    }
    let inventory = integrity::assemble(plan, |target| {
        verified
            .remove(target)
            .context("Missing verified release target")
    })?;
    for target in inventory.targets.values() {
        for reference in target
            .components
            .values()
            .map(|c| &c.artifact)
            .chain(target.packages.iter().map(|p| &p.artifact))
        {
            if reference.origin_tag != tag {
                origins.verify(&reference.origin_tag, &mut BTreeSet::new())?;
            }
        }
    }
    psess_protocol::components::validate_inventory_provenance(
        &inventory,
        &origins.inventories,
        REPOSITORY,
    )?;
    drop(origins);
    let inventory_name = integrity::write_inventory(&dir, &inventory)?;
    let provenance_name = format!("provenance-components-{}.json", inventory.channel);
    common::write_json(
        &dir.join(&provenance_name),
        &json!({"schemaVersion":2,"workflow":WORKFLOW,"version":inventory.version,"sourceSha":inventory.source_sha,"channel":inventory.channel,"runId":run,
        "inventory":{"name":inventory_name,"size":fs::metadata(dir.join(&inventory_name))?.len(),"sha256":common::sha256_file(&dir.join(&inventory_name))?},"targets":provenance_hashes}),
    )?;
    metadata_files.insert(provenance_name);
    let notes_directory = tempfile::tempdir()?;
    let notes_path = notes_directory.path().join("notes.txt");
    let notes = common::capture(
        Command::new("python3")
            .current_dir(common::root()?)
            .args(["-B", "xtask", "release", "notes", "--tag", &tag]),
    )?;
    fs::write(
        &notes_path,
        format!(
            "{notes}\n\nCollection source: [`{sha}`](https://github.com/{REPOSITORY}/commit/{sha}). Component build sources are retained in `{inventory_name}`.\n",
            sha = inventory.source_sha
        ),
    )?;
    let release = match Releases::load()?.lookup(&tag)? {
        Some(release) => {
            ensure!(
                release["target_commitish"] == inventory.source_sha,
                "Existing collection source mismatch"
            );
            release
        }
        None => {
            ensure!(
                var("CREATE_RELEASE", "false") == "true",
                "Platform repair requires an existing release"
            );
            serde_json::from_slice(&gh(&[
                "api",
                "--method",
                "POST",
                &format!("repos/{REPOSITORY}/releases"),
                "-f",
                &format!("tag_name={tag}"),
                "-f",
                &format!("target_commitish={}", inventory.source_sha),
                "-f",
                &format!("name={tag}"),
                "-F",
                &format!("body=@{}", notes_path.display()),
                "-F",
                "draft=true",
                "-F",
                &format!(
                    "prerelease={}",
                    !version(&inventory.version)?.pre.is_empty()
                ),
            ])?)?
        }
    };
    let release_id = release["id"].as_u64().context("Missing release ID")?;
    let release_date = release["published_at"]
        .as_str()
        .or_else(|| release["created_at"].as_str())
        .context("Missing release date")?;
    integrity::manifests_at(&dir, release_date, &inventory, &inventory_name)?;
    // Never re-upload old component/package binaries. Inventory and feeds are last.
    for name in &binaries {
        upload_immutable(&tag, &release, &dir.join(name))?;
    }
    for name in &metadata_files {
        upload_metadata(&tag, &release, &dir.join(name))?;
    }
    let fresh = api(&format!("repos/{REPOSITORY}/releases/{release_id}"))?;
    let mut checked = BTreeMap::new();
    for target in inventory.targets.values() {
        for reference in target
            .components
            .values()
            .map(|c| &c.artifact)
            .chain(target.packages.iter().map(|p| &p.artifact))
        {
            if reference.origin_tag == tag {
                verify_origin_once(&fresh, reference, &mut checked)?;
            }
        }
    }
    upload_metadata(&tag, &fresh, &dir.join(&inventory_name))?;
    let mut feeds = BTreeSet::new();
    for target in inventory
        .targets
        .keys()
        .filter(|id| super::target(id).is_ok_and(|t| t.desktop))
    {
        for prefix in [CLIENT, "daemon"] {
            let name = format!("{prefix}-{}-{target}.json", inventory.channel);
            upload_metadata(&tag, &fresh, &dir.join(&name))?;
            feeds.insert(name);
        }
    }
    let uploaded = api(&format!("repos/{REPOSITORY}/releases/{release_id}"))?;
    for name in metadata_files
        .iter()
        .chain(&feeds)
        .chain(std::iter::once(&inventory_name))
    {
        let bytes = trusted_asset_bytes(&uploaded, name)?;
        ensure!(
            bytes == fs::read(dir.join(name))?,
            "Uploaded release metadata differs: {name}"
        );
    }
    gh(&[
        "api",
        "--method",
        "PATCH",
        &format!("repos/{REPOSITORY}/releases/{release_id}"),
        "-f",
        &format!("tag_name={tag}"),
        "-F",
        "draft=false",
        "-F",
        &format!(
            "prerelease={}",
            !version(&inventory.version)?.pre.is_empty()
        ),
    ])?;
    Ok(())
}
pub(super) fn recovery(args: &[String]) -> Result<()> {
    repository()?;
    ensure!(
        args.is_empty() || args == ["--download"],
        "recovery [--download]"
    );
    let run = required("RECOVERY_RUN_ID")?;
    ensure!(
        numeric_id(&run) && run != var("GITHUB_RUN_ID", ""),
        "Recovery requires an exact prior run ID"
    );
    let info = api(&format!("repos/{REPOSITORY}/actions/runs/{run}"))?;
    ensure!(
        info["path"] == WORKFLOW
            && info["event"] == "workflow_dispatch"
            && info["status"] == "completed"
            && info["head_repository"]["full_name"] == REPOSITORY,
        "Recovery requires a completed canonical Native Release run"
    );
    let targets: Vec<String> = serde_json::from_str(&required("RECOVERY_TARGETS")?)?;
    ensure!(
        !targets.is_empty() && targets.iter().collect::<BTreeSet<_>>().len() == targets.len(),
        "Invalid recovery target inventory"
    );
    let pages: Value = serde_json::from_slice(&gh(&[
        "api",
        &format!("repos/{REPOSITORY}/actions/runs/{run}/artifacts?per_page=100"),
        "--paginate",
        "--slurp",
    ])?)?;
    let artifacts: Vec<&Value> = pages
        .as_array()
        .context("Invalid artifact pages")?
        .iter()
        .flat_map(|p| p["artifacts"].as_array().into_iter().flatten())
        .collect();
    for id in &targets {
        target(id)?;
        let name = format!("native-release-{id}");
        let matches: Vec<_> = artifacts.iter().filter(|a| a["name"] == name).collect();
        ensure!(
            matches.len() == 1 && matches[0]["expired"] == false,
            "Expected exactly one unexpired artifact for {id}"
        );
    }
    if !args.is_empty() {
        let dir = directory()?;
        fs::create_dir_all(&dir)?;
        for id in targets {
            gh(&[
                "run",
                "download",
                &run,
                "--repo",
                REPOSITORY,
                "--name",
                &format!("native-release-{id}"),
                "--dir",
                dir.to_str().context("Invalid artifact directory")?,
            ])?;
        }
    }
    Ok(())
}
pub(super) fn rollout() -> Result<()> {
    repository()?;
    let tag = required("SOURCE_TAG")?;
    let v = tag_version(&tag)?;
    ensure!(tag == format!("v{v}"), "Canonical release tag required");
    let amount = hours(&required("NEW_HOURS")?)?;
    use base64::Engine;
    use sha2::Digest;
    let mut origins = Origins::default();
    let (release, bytes) = origins.load(&tag, &mut BTreeSet::new())?;
    let inventory_pin =
        base64::engine::general_purpose::STANDARD.encode(sha2::Sha512::digest(bytes));
    let inventory = origins
        .inventories
        .get(&tag)
        .context("Missing authenticated rollout inventory")?;
    let targets: Vec<_> = inventory
        .targets
        .keys()
        .filter_map(|id| target(id).ok().filter(|t| t.desktop))
        .collect();
    let dir = tempfile::tempdir()?;
    let mut updates = Vec::new();
    for t in targets {
        let name = format!("{CLIENT}-{}-{}.json", channel(&v), t.id());
        let manifest: Value = serde_json::from_slice(&asset_bytes(asset(&release, &name)?)?)?;
        ensure!(
            manifest["collectionVersion"] == v.to_string()
                && manifest["channel"] == channel(&v)
                && manifest["platform"] == t.platform
                && manifest["arch"] == t.arch,
            "Rollout manifest identity mismatch"
        );
        let expected = inventory
            .targets
            .get(&t.id())
            .and_then(|t| {
                t.components
                    .get(&psess_protocol::components::ComponentId::App)
            })
            .context("Missing app cohort")?;
        ensure!(
            manifest["schemaVersion"] == 2
                && manifest["collectionSourceSha"] == inventory.source_sha
                && manifest["component"] == serde_json::to_value(expected)?,
            "Rollout feed does not reference authenticated component inventory"
        );
        ensure!(
            manifest["inventory"]["sha512"] == inventory_pin,
            "Rollout inventory pin mismatch"
        );
        let updated = integrity::restamp(manifest, amount)?;
        let path = dir.path().join(name);
        common::write_json(&path, &updated)?;
        updates.push(path);
    }
    for path in updates {
        upload(&tag, &path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn prior_release_stays_in_channel_and_refuses_ambiguous_tags() {
        let releases = Releases(vec![
            ("v1.1.1".into(), 7, false),
            ("v1.1.2".into(), 8, true),
            ("v1.1.2-beta.1".into(), 9, false),
            ("v1.2.0".into(), 10, false),
            ("v1.1.1".into(), 11, true),
            ("v1.0.1".into(), 12, false),
        ]);
        assert_eq!(releases.prior(&version("1.1.2").unwrap()), Some("v1.1.1"));
        assert_eq!(
            releases.prior(&version("1.1.2-beta.2").unwrap()),
            Some("v1.1.2-beta.1")
        );
        assert!(releases.lookup("v1.1.1").is_err());
        assert!(releases.lookup("v1.0.0").unwrap().is_none());
    }

    #[test]
    fn origin_assets_require_exact_url_hash_size_and_publisher() {
        let reference = psess_protocol::components::ArtifactRef {
            url:"https://github.com/emotionbug/Passession/releases/download/v0.13.26/component.tar.gz".into(),
            sha256:"a".repeat(64),size:42,format:"tar.gz".into(),origin_tag:"v0.13.26".into(),
        };
        let release = json!({"assets":[{"name":"component.tar.gz","size":42,"browser_download_url":reference.url,"digest":format!("sha256:{}",reference.sha256),"uploader":{"login":"github-actions[bot]"}}]});
        verify_remote_artifact(&release, &reference).unwrap();
        let mut draft = release.clone();
        draft["draft"] = json!(true);
        draft["tag_name"] = json!("v0.13.26");
        draft["assets"][0]["browser_download_url"] = json!(
            "https://github.com/emotionbug/Passession/releases/download/untagged-d84fe91d/component.tar.gz"
        );
        verify_remote_artifact(&draft, &reference).unwrap();
        let mut other_tag = draft.clone();
        other_tag["tag_name"] = json!("v0.13.27");
        assert!(verify_remote_artifact(&other_tag, &reference).is_err());
        let mut published_untagged = draft.clone();
        published_untagged["draft"] = json!(false);
        assert!(verify_remote_artifact(&published_untagged, &reference).is_err());
        for (key, value) in [
            ("size", json!(43)),
            ("digest", json!(format!("sha256:{}", "b".repeat(64)))),
            (
                "browser_download_url",
                json!("https://example.invalid/component.tar.gz"),
            ),
            ("uploader", json!({"login":"untrusted"})),
        ] {
            let mut corrupt = release.clone();
            corrupt["assets"][0][key] = value;
            assert!(
                verify_remote_artifact(&corrupt, &reference).is_err(),
                "{key}"
            );
        }
    }
    #[test]
    fn failed_upload_never_reaches_feeds() {
        let binaries = BTreeSet::from(["app.zip".into(), "daemon.zip".into()]);
        let feeds = BTreeSet::from(["app.json".into()]);
        let retained = BTreeSet::from(["provenance.json".into()]);
        let mut sent = Vec::new();
        assert!(
            upload_ordered(Path::new("."), &binaries, &retained, &feeds, |p| {
                sent.push(p.file_name().unwrap().to_str().unwrap().to_owned());
                if sent.len() == 2 {
                    bail!("upload failed");
                }
                Ok(())
            })
            .is_err()
        );
        assert_eq!(sent, ["app.zip", "daemon.zip"]);
        sent.clear();
        upload_ordered(Path::new("."), &binaries, &retained, &feeds, |p| {
            sent.push(p.file_name().unwrap().to_str().unwrap().to_owned());
            Ok(())
        })
        .unwrap();
        assert_eq!(
            sent,
            ["app.zip", "daemon.zip", "provenance.json", "app.json"]
        );
    }
}
