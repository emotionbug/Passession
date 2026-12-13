//! Host tools receive only fixed arguments, validated identifiers and private staging paths.
use super::{Build, Device, MAX_PNG, PACKAGE, Picture, digest};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    env,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{io::AsyncReadExt, process::Command};

const MAX_TEXT: u64 = 1024 * 1024;
const XCRUN: &str = "/usr/bin/xcrun";

// Do not resolve a relative PATH entry (including the workspace itself) or
// accept command wrappers from a checkout. Android SDK installs often put only
// platform-tools, not the versioned build-tools directory, on PATH.
pub(super) struct Tools {
    adb: Option<PathBuf>,
    aapt: Option<PathBuf>,
}

impl Tools {
    pub(super) fn new(root: &Path) -> Self {
        let sdk = ["ANDROID_SDK_ROOT", "ANDROID_HOME"]
            .into_iter()
            .filter_map(env::var_os)
            .map(PathBuf::from)
            .find(|p| p.is_absolute());
        let locate = |name: &str, fallback: Vec<PathBuf>| {
            let path = env::var_os("PATH").unwrap_or_default();
            let file = format!("{name}{}", env::consts::EXE_SUFFIX);
            env::split_paths(&path)
                .chain(fallback)
                .filter(|p| p.is_absolute())
                .filter_map(|p| p.join(&file).canonicalize().ok())
                .find(|p| !p.starts_with(root) && p.is_file())
        };
        let adb = locate(
            "adb",
            sdk.iter().map(|s| s.join("platform-tools")).collect(),
        );
        let mut versions = sdk
            .and_then(|s| s.join("build-tools").read_dir().ok())
            .into_iter()
            .flatten()
            .take(128)
            .flatten()
            .map(|entry| entry.path())
            .collect::<Vec<_>>();
        versions.sort_unstable_by(|a, b| b.cmp(a));
        Self {
            adb,
            aapt: locate("aapt2", versions),
        }
    }

    pub(super) fn can_inspect_apk(&self) -> bool {
        self.aapt.is_some()
    }

    async fn adb(
        &self,
        device: &Device,
        args: &[&str],
        limit: u64,
        seconds: u64,
    ) -> Result<Vec<u8>> {
        let mut cmd = Command::new(self.adb.as_ref().context("devices.noAdb")?);
        // A reconnect can reuse a serial between selection and the next
        // command. Target only the transport that the owner reviewed.
        let transport = device.transport.context("devices.changed")?;
        cmd.arg("-t").arg(transport.to_string()).args(args);
        output(cmd, limit, seconds).await
    }

    pub(super) async fn android(&self) -> Result<Vec<Device>> {
        let mut cmd = Command::new(self.adb.as_ref().context("devices.noAdb")?);
        cmd.args(["devices", "-l"]);
        android_list(std::str::from_utf8(&output(cmd, MAX_TEXT, 6).await?)?)
    }

    pub(super) async fn select(&self, expected: &Value) -> Result<Device> {
        let list = match expected["platform"].as_str() {
            Some("android") => self.android().await?,
            Some("ios") => ios().await?,
            _ => anyhow::bail!("devices.changed"),
        };
        let mut matches = list.into_iter().filter(|d| expected["id"] == d.id);
        let selected = matches.next().context("devices.changed")?;
        ensure!(
            matches.next().is_none()
                && selected.state == "ready"
                && !selected.simulator
                && serde_json::to_value(&selected)? == *expected,
            "devices.changed"
        );
        Ok(selected)
    }

    pub(super) async fn apk(&self, path: &Path) -> Result<(String, String)> {
        let aapt = self.aapt.as_ref().context("devices.noAapt")?;
        let mut id = Command::new(aapt);
        id.args(["dump", "packagename"]).arg(path);
        ensure!(
            std::str::from_utf8(&output(id, 4096, 6).await?)?.trim() == PACKAGE,
            "devices.wrongPackage"
        );
        let mut cmd = Command::new(aapt);
        cmd.args(["dump", "badging"]).arg(path);
        let bytes = output(cmd, MAX_TEXT, 6).await?;
        apk_fields(std::str::from_utf8(&bytes)?)
    }

    pub(super) async fn install(&self, device: &Device, staged: &Path) -> Result<()> {
        let path = staged.to_str().context("devices.invalidPath")?;
        if device.platform == "android" {
            let bytes = self
                .adb(
                    device,
                    &["install", "-r", "--user", "current", path],
                    MAX_TEXT,
                    32,
                )
                .await?;
            ensure!(
                std::str::from_utf8(&bytes)?
                    .lines()
                    .any(|line| line.trim() == "Success"),
                "devices.installFailed"
            );
        } else {
            apple(
                &["device", "install", "app", "--device", &device.id, path],
                32,
            )
            .await?;
        }
        Ok(())
    }

    pub(super) async fn launch(&self, device: &Device) -> Result<()> {
        if device.platform == "android" {
            let bytes = self
                .adb(
                    device,
                    &[
                        "shell",
                        "am",
                        "start",
                        "-W",
                        "--user",
                        "current",
                        "-n",
                        "sh.paseo.sessions/.MainActivity",
                    ],
                    MAX_TEXT,
                    12,
                )
                .await?;
            ensure!(
                std::str::from_utf8(&bytes)?
                    .lines()
                    .any(|line| line.trim() == "Status: ok"),
                "devices.launchFailed"
            );
        } else {
            apple(
                &[
                    "device", "process", "launch", "--device", &device.id, PACKAGE,
                ],
                12,
            )
            .await?;
        }
        Ok(())
    }

    // Android exposes the installed file. iOS does not: use a successful install
    // receipt plus the OS-assigned container URL and both version fields. Never
    // treat a version alone (or a receipt for another device) as a binary match.
    pub(super) async fn installed(&self, device: &Device, build: &Build) -> Result<String> {
        if device.platform == "android" {
            let bytes = self
                .adb(
                    device,
                    &["shell", "pm", "path", "--user", "current", PACKAGE],
                    8192,
                    5,
                )
                .await?;
            let path = installed_path(std::str::from_utf8(&bytes)?)?;
            let bytes = self
                .adb(device, &["shell", "sha256sum", path], 8192, 7)
                .await?;
            let mut fields = std::str::from_utf8(&bytes)?.split_ascii_whitespace();
            ensure!(
                fields.next() == Some(build.sha256.as_str())
                    && fields.next() == Some(path)
                    && fields.next().is_none(),
                "devices.mismatch"
            );
            Ok(build.sha256.clone())
        } else {
            let apps = apple(
                &[
                    "device",
                    "info",
                    "apps",
                    "--device",
                    &device.id,
                    "--bundle-id",
                    PACKAGE,
                ],
                8,
            )
            .await?;
            ios_receipt(&apps, build)
        }
    }

    pub(super) async fn capture(&self, device: &Device) -> Result<Picture> {
        ensure!(device.platform == "android", "devices.importHint");
        let bytes = self
            .adb(device, &["exec-out", "screencap", "-p"], MAX_PNG, 12)
            .await?;
        tokio::task::spawn_blocking(move || Picture::new(bytes)).await?
    }
}

async fn output(mut command: Command, limit: u64, seconds: u64) -> Result<Vec<u8>> {
    // Ignore diagnostics: these can include device-generated text or host paths.
    let mut child = command
        .current_dir(env::temp_dir())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("devices.toolFailed")?;
    let run = async {
        let mut bytes = Vec::new();
        child
            .stdout
            .take()
            .context("devices.toolFailed")?
            .take(limit + 1)
            .read_to_end(&mut bytes)
            .await?;
        ensure!(
            bytes.len() as u64 <= limit && child.wait().await?.success(),
            "devices.toolFailed"
        );
        Ok(bytes)
    };
    tokio::time::timeout(Duration::from_secs(seconds), run)
        .await
        .context("devices.timeout")?
}

fn clean(name: &str) -> String {
    name.chars()
        .filter(|c| !super::unsafe_char(*c))
        .take(80)
        .collect()
}

fn android_list(text: &str) -> Result<Vec<Device>> {
    let mut lines = text.lines();
    ensure!(
        lines
            .next()
            .is_some_and(|line| line.trim() == "List of devices attached"),
        "devices.toolFailed"
    );
    let mut devices = Vec::new();
    for line in lines.filter(|s| !s.trim().is_empty()) {
        let mut parts = line.split_ascii_whitespace();
        let Some(id) = parts.next() else { continue };
        let state = parts.next().unwrap_or("");
        let field = |key: &str| parts.clone().find_map(|f| f.strip_prefix(key));
        let model = field("model:").unwrap_or("Android");
        let product = field("product:").unwrap_or_default();
        let transport = field("transport_id:")
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|n| *n != 0);
        let simulator = id.starts_with("emulator-")
            || product.starts_with("sdk_")
            || model.starts_with("sdk_gphone");
        let valid = id.len() <= 192
            && id.as_bytes()[0].is_ascii_alphanumeric()
            && id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_.:".contains(&c));
        let state = match state {
            "device" if valid && transport.is_some() => "ready",
            "unauthorized" | "no" => "unauthorized",
            "offline" => "offline",
            _ => "unavailable",
        };
        devices.push(Device {
            platform: "android".into(),
            id: clean_id(id),
            name: clean(&model.replace('_', " ")),
            state: state.into(),
            simulator,
            transport,
        });
        ensure!(devices.len() <= 64, "devices.toolFailed");
    }
    Ok(devices)
}

fn clean_id(id: &str) -> String {
    id.chars()
        .filter(|c| !super::unsafe_char(*c))
        .take(192)
        .collect()
}

fn apk_fields(text: &str) -> Result<(String, String)> {
    let first = text.lines().next().context("devices.wrongPackage")?;
    let data = first
        .strip_prefix(&format!("package: name='{PACKAGE}' versionCode='"))
        .context("devices.wrongPackage")?;
    let (code, rest) = data.split_once('\'').context("devices.wrongPackage")?;
    let version = rest
        .split_once(" versionName='")
        .and_then(|(_, s)| s.split_once('\''))
        .map(|(v, _)| v)
        .context("devices.wrongPackage")?;
    ensure!(code.parse::<u64>().is_ok(), "devices.wrongPackage");
    Ok((version.into(), code.into()))
}

// adb shell joins argv before handing it to the device shell. Never pass a
// package-manager path through without rejecting metacharacters and traversal.
fn installed_path(text: &str) -> Result<&str> {
    let path = text
        .trim()
        .strip_prefix("package:")
        .context("devices.mismatch")?;
    ensure!(
        path.starts_with("/data/app/")
            && path.ends_with("/base.apk")
            && !path.contains("..")
            && path
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/._-+=~".contains(&b))
            && path
                .split('/')
                .any(|p| p.strip_prefix(PACKAGE).is_some_and(|v| v.starts_with('-'))),
        "devices.mismatch"
    );
    Ok(path)
}

async fn apple(args: &[&str], seconds: u64) -> Result<Value> {
    ensure!(cfg!(target_os = "macos"), "devices.noApple");
    let output_file = tempfile::NamedTempFile::new()?;
    let mut cmd = Command::new(XCRUN);
    cmd.arg("devicectl")
        .args(args)
        .arg("--json-output")
        .arg(output_file.path());
    output(cmd, MAX_TEXT, seconds).await?;
    let mut bytes = Vec::new();
    tokio::fs::File::open(output_file.path())
        .await?
        .take(MAX_TEXT + 1)
        .read_to_end(&mut bytes)
        .await?;
    ensure!(bytes.len() as u64 <= MAX_TEXT, "devices.toolFailed");
    let mut response: Value = serde_json::from_slice(&bytes).context("devices.toolFailed")?;
    ensure!(
        response["info"]["outcome"] == "success",
        "devices.toolFailed"
    );
    Ok(response["result"].take())
}

pub(super) async fn ios() -> Result<Vec<Device>> {
    let result = apple(&["list", "devices"], 8).await?;
    ios_list(&result)
}

fn ios_list(result: &Value) -> Result<Vec<Device>> {
    let mut devices = Vec::new();
    for entry in result["devices"].as_array().context("devices.toolFailed")? {
        let hw = &entry["hardwareProperties"];
        if hw["platform"] != "iOS" {
            continue;
        }
        let connection = &entry["connectionProperties"];
        let props = &entry["deviceProperties"];
        let id = entry["identifier"].as_str().unwrap_or_default();
        let state = if connection["pairingState"] != "paired" {
            "unauthorized"
        } else if connection["tunnelState"] != "connected"
            && connection["tunnelState"] != "available"
        {
            "offline"
        } else if uuid::Uuid::parse_str(id).is_err()
            || hw["reality"] != "physical"
            || props["developerModeStatus"] != "enabled"
        {
            "unavailable"
        } else {
            "ready"
        };
        devices.push(Device {
            platform: "ios".into(),
            id: clean_id(id),
            name: clean(props["name"].as_str().unwrap_or("iOS")),
            state: state.into(),
            simulator: hw["reality"] == "simulator",
            transport: None,
        });
        ensure!(devices.len() <= 64, "devices.toolFailed");
    }
    Ok(devices)
}

pub(super) async fn simulators() -> Result<Vec<Device>> {
    ensure!(cfg!(target_os = "macos"), "devices.noApple");
    let mut cmd = Command::new(XCRUN);
    cmd.args(["simctl", "list", "devices", "booted", "--json"]);
    let result: Value = serde_json::from_slice(&output(cmd, MAX_TEXT, 8).await?)?;
    let mut devices = Vec::new();
    for (runtime, list) in result["devices"]
        .as_object()
        .context("devices.toolFailed")?
    {
        if !runtime.contains("iOS") {
            continue;
        }
        for entry in list
            .as_array()
            .into_iter()
            .flatten()
            .filter(|d| d["state"] == "Booted")
        {
            devices.push(Device {
                platform: "ios".into(),
                id: clean_id(entry["udid"].as_str().unwrap_or_default()),
                name: clean(entry["name"].as_str().unwrap_or("iOS")),
                state: "ready".into(),
                simulator: true,
                transport: None,
            });
            ensure!(devices.len() <= 64, "devices.toolFailed");
        }
    }
    Ok(devices)
}

pub(super) async fn ios_fields(path: &Path) -> Result<(String, String)> {
    ensure!(cfg!(target_os = "macos"), "devices.noApple");
    let mut cmd = Command::new("/usr/bin/plutil");
    cmd.args(["-convert", "json", "-o", "-"])
        .arg(path.join("Info.plist"));
    let plist: Value = serde_json::from_slice(&output(cmd, MAX_TEXT, 5).await?)?;
    ensure!(
        plist["CFBundleIdentifier"] == PACKAGE
            && plist["CFBundlePackageType"] == "APPL"
            && plist["LSRequiresIPhoneOS"] == true,
        "devices.wrongPackage"
    );
    let mut verify = Command::new("/usr/bin/codesign");
    verify.args(["--verify", "--strict", "--deep"]).arg(path);
    output(verify, MAX_TEXT, 8)
        .await
        .context("devices.unsigned")?;
    Ok((
        plist["CFBundleShortVersionString"]
            .as_str()
            .context("devices.wrongPackage")?
            .into(),
        plist["CFBundleVersion"]
            .as_str()
            .context("devices.wrongPackage")?
            .into(),
    ))
}

fn ios_receipt(result: &Value, build: &Build) -> Result<String> {
    let [app] = result["apps"]
        .as_array()
        .context("devices.mismatch")?
        .as_slice()
    else {
        anyhow::bail!("devices.mismatch")
    };
    let url = app["url"].as_str().context("devices.mismatch")?;
    ensure!(
        app["bundleIdentifier"] == PACKAGE
            && app["bundleVersion"] == build.code
            && app["version"] == build.version
            && url.starts_with("file:///")
            && url.contains("/Bundle/Application/")
            && url.trim_end_matches('/').ends_with("/Passession.app"),
        "devices.mismatch"
    );
    Ok(digest(&serde_json::to_vec(&json!([url, build.sha256]))?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unauthorized_offline_and_simulated_targets_are_not_admitted() {
        let list = android_list("List of devices attached\nphysical device model:Pixel_8 transport_id:1\nwireless:1234 unauthorized transport_id:2\nemulator-5554 device transport_id:3\nbad offline\n-s device transport_id:4\nold device\n").unwrap();
        assert_eq!(list[0].state, "ready");
        assert_eq!(list[1].state, "unauthorized");
        assert!(list[2].simulator);
        assert_eq!(list[3].state, "offline");
        assert_eq!(list[4].state, "unavailable");
        assert_eq!(list[5].state, "unavailable");
        let mut data = json!({"devices":[{"identifier":"c9bb18cc-fa31-4adc-b00c-d34c28c88c7b", "hardwareProperties":{"platform":"iOS","reality":"physical"},"connectionProperties":{"pairingState":"paired","tunnelState":"connected"},"deviceProperties":{"developerModeStatus":"enabled"}}]});
        assert_eq!(ios_list(&data).unwrap()[0].state, "ready");
        data["devices"][0]["connectionProperties"]["tunnelState"] = json!("disconnected");
        assert_eq!(ios_list(&data).unwrap()[0].state, "offline");
    }

    #[test]
    fn package_identity_must_be_exact_and_shell_paths_cannot_be_injected() {
        assert_eq!(
            apk_fields("package: name='sh.paseo.sessions' versionCode='37' versionName='1.2.0'")
                .unwrap(),
            ("1.2.0".into(), "37".into())
        );
        assert!(
            apk_fields(
                "package: name='sh.paseo.sessions.fake' versionCode='37' versionName='1.2.0'"
            )
            .is_err()
        );
        let path = "package:/data/app/~~00==/sh.paseo.sessions-ab_7==/base.apk";
        assert!(installed_path(path).is_ok());
        for malicious in [
            path.replace("ab", "ab;id"),
            path.replace("ab", "$(id)"),
            path.replace("ab", "../"),
            path.replace("sessions-", "sessions.fake-"),
            format!("{path}\n{path}"),
        ] {
            assert!(installed_path(&malicious).is_err());
        }
    }
}
