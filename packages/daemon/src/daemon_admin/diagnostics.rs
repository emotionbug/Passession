use crate::state::AppState;
use anyhow::{Context, Result};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    path::Path,
    time::{Duration, Instant},
};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

fn section(title: &str, entries: impl IntoIterator<Item = (String, String)>) -> String {
    let mut output = title.to_owned();
    for (label, value) in entries {
        output.push_str(&format!("\n  {label}: {value}"));
    }
    output
}
fn count<'a>(items: impl Iterator<Item = &'a Value>, key: &str) -> String {
    let mut counts = BTreeMap::new();
    for item in items {
        *counts
            .entry(item[key].as_str().unwrap_or("unknown"))
            .or_insert(0usize) += 1;
    }
    if counts.is_empty() {
        "none".into()
    } else {
        counts
            .into_iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(", ")
    }
}
fn bytes(value: u64) -> String {
    let units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut size = value as f64;
    let mut index = 0;
    while size >= 1024.0 && index < units.len() - 1 {
        size /= 1024.0;
        index += 1;
    }
    format!("{size:.1} {}", units[index])
}
fn entries<const N: usize>(items: [(&str, String); N]) -> Vec<(String, String)> {
    items.into_iter().map(|(k, v)| (k.to_owned(), v)).collect()
}

pub(super) fn workspace_section(
    projects: Result<Vec<Value>>,
    workspaces: Result<Vec<Value>>,
) -> String {
    fn counts(items: &[Value]) -> String {
        let active = items.iter().filter(|v| v["archivedAt"].is_null()).count();
        format!("{active} active / {} total", items.len())
    }

    let mut rows = Vec::with_capacity(3);
    match projects {
        Ok(projects) => rows.push(("Projects".into(), counts(&projects))),
        Err(error) => rows.push(("Projects error".into(), error.to_string())),
    }
    match workspaces {
        Ok(workspaces) => {
            rows.push(("Workspaces".into(), counts(&workspaces)));
            rows.push((
                "Workspaces by kind".into(),
                count(
                    workspaces.iter().filter(|v| v["archivedAt"].is_null()),
                    "kind",
                ),
            ));
        }
        Err(error) => rows.push(("Workspaces error".into(), error.to_string())),
    }
    section("Workspaces", rows)
}

struct NativeMetrics {
    rss: u64,
    virtual_memory: u64,
    os: String,
    cores: usize,
    load: Option<[f64; 3]>,
    available: u64,
    total: u64,
}

#[cfg(not(windows))]
fn native_metrics() -> Result<NativeMetrics> {
    let system = sysinfo::System::new_all()?;
    let process = system
        .process(sysinfo::Pid::from_u32(std::process::id()))
        .context("Current process metrics unavailable")?;
    Ok(NativeMetrics {
        rss: process.memory(),
        virtual_memory: process.virtual_memory(),
        os: sysinfo::System::long_os_version().unwrap_or_else(|_| "unknown".into()),
        cores: system.cpus().len(),
        load: sysinfo::System::load_average()
            .ok()
            .map(|v| [v.one, v.five, v.fifteen]),
        available: system.available_memory(),
        total: system.total_memory(),
    })
}

#[cfg(windows)]
fn windows_version() -> Option<String> {
    use windows_sys::{
        Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW},
        core::{PCWSTR, w},
    };

    fn value(name: PCWSTR) -> Option<String> {
        let mut buffer = [0u16; 256];
        let mut size = size_of_val(&buffer) as u32;
        let status = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                w!("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion"),
                name,
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                buffer.as_mut_ptr().cast(),
                &mut size,
            )
        };
        (status == 0)
            .then(|| String::from_utf16_lossy(&buffer[..(size as usize / 2).saturating_sub(1)]))
    }

    // Windows 11 can still report "Windows 10" in ProductName.
    let product = value(w!("ProductName"))?;
    let build = value(w!("CurrentBuildNumber")).and_then(|n| n.parse::<u32>().ok());
    Some(if build.is_some_and(|n| n >= 22000) {
        product.replace("Windows 10 ", "Windows 11 ")
    } else {
        product
    })
}

#[cfg(windows)]
fn native_metrics() -> Result<NativeMetrics> {
    use windows_sys::Win32::System::{
        ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX},
        SystemInformation::{GetSystemInfo, GlobalMemoryStatusEx, MEMORYSTATUSEX, SYSTEM_INFO},
        Threading::GetCurrentProcess,
    };

    let mut process = PROCESS_MEMORY_COUNTERS_EX {
        cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        ..Default::default()
    };
    let mut memory = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    let mut system = SYSTEM_INFO::default();
    unsafe {
        if GetProcessMemoryInfo(GetCurrentProcess(), (&raw mut process).cast(), process.cb) == 0 {
            return Err(std::io::Error::last_os_error())
                .context("Current process metrics unavailable");
        }
        if GlobalMemoryStatusEx(&mut memory) == 0 {
            return Err(std::io::Error::last_os_error()).context("System memory unavailable");
        }
        GetSystemInfo(&mut system);
    }
    Ok(NativeMetrics {
        rss: process.WorkingSetSize as u64,
        virtual_memory: process.PrivateUsage as u64,
        os: windows_version().unwrap_or_else(|| "unknown".into()),
        cores: system.dwNumberOfProcessors as usize,
        load: None,
        available: memory.ullAvailPhys,
        total: memory.ullTotalPhys,
    })
}

pub async fn collect(app: &AppState, started: Instant) -> Result<String> {
    let mut sections = vec![section(
        "PSESS diagnostics",
        entries([
            ("Collected at", chrono::Utc::now().to_rfc3339()),
            (
                "Server ID",
                app.transport.identity()["serverId"]
                    .as_str()
                    .unwrap_or("unknown")
                    .into(),
            ),
            ("Daemon version", crate::VERSION.into()),
        ]),
    )];
    let home = app.home.clone();
    let executable = app.executable.clone();
    let native = tokio::task::spawn_blocking(move || {
        let metrics = native_metrics()?;
        let process_section = section(
            "Daemon process",
            entries([
                ("PID", std::process::id().to_string()),
                ("Runtime", "native Rust".into()),
                ("Executable", executable.display().to_string()),
                (
                    "PATH",
                    std::env::var_os("PATH")
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "unset".into()),
                ),
                (
                    "Shell",
                    std::env::var("SHELL")
                        .or_else(|_| std::env::var("ComSpec"))
                        .unwrap_or_else(|_| "unset".into()),
                ),
                ("Uptime", format!("{}s", started.elapsed().as_secs())),
                ("PSESS home", home.display().to_string()),
                ("RSS", bytes(metrics.rss)),
                ("Virtual memory", bytes(metrics.virtual_memory)),
            ]),
        );
        let system_section = section(
            "System",
            entries([
                ("OS", metrics.os),
                (
                    "Platform",
                    format!("{} {}", std::env::consts::OS, std::env::consts::ARCH),
                ),
                ("CPU cores", metrics.cores.to_string()),
                (
                    "Load avg",
                    metrics
                        .load
                        .map(|[one, five, fifteen]| format!("{one:.2}, {five:.2}, {fifteen:.2}"))
                        .unwrap_or_else(|| "unavailable".into()),
                ),
                (
                    "Memory free",
                    format!("{} / {}", bytes(metrics.available), bytes(metrics.total)),
                ),
            ]),
        );
        let disk_section = match crate::files::filesystem_space(&home) {
            Ok((available, total)) => section(
                "Disk",
                entries([
                    ("Path", home.display().to_string()),
                    ("Free", format!("{} / {}", bytes(available), bytes(total))),
                ]),
            ),
            Err(error) => section("Disk", entries([("Error", error.to_string())])),
        };
        Ok::<_, anyhow::Error>(vec![process_section, system_section, disk_section])
    })
    .await?;
    match native {
        Ok(values) => sections.extend(values),
        Err(e) => sections.push(section(
            "Native system metrics",
            entries([("Error", e.to_string())]),
        )),
    }
    let listen = app.transport.listen_string();
    let kind = match listen.as_deref() {
        None => "not configured",
        Some(s) if s.starts_with('/') || s.starts_with("unix://") => "local socket",
        Some(s) if s.starts_with("\\\\.\\pipe\\") || s.starts_with("pipe://") => "local pipe",
        _ => "direct TCP",
    };
    sections.push(section(
        "Runtime config",
        entries([("Listen", kind.into())]),
    ));
    match app.agents.list_snapshots().await {
        Ok(agents) => sections.push(section(
            "Agents",
            entries([
                ("Total", agents.len().to_string()),
                ("By provider", count(agents.iter(), "provider")),
                ("By lifecycle", count(agents.iter(), "lifecycle")),
                (
                    "Pending permissions",
                    agents
                        .iter()
                        .map(|v| {
                            v["pendingPermissions"]
                                .as_array()
                                .map(Vec::len)
                                .or_else(|| v["pendingPermissions"].as_object().map(|m| m.len()))
                                .unwrap_or(0)
                        })
                        .sum::<usize>()
                        .to_string(),
                ),
            ]),
        )),
        Err(e) => sections.push(section("Agents", entries([("Error", e.to_string())]))),
    }
    let (projects, workspaces) =
        tokio::join!(app.projects.list_projects(), app.projects.list_workspaces());
    sections.push(workspace_section(projects, workspaces));
    match app.providers.list(None, false).await {
        Ok(providers) => sections.push(section(
            "Providers",
            entries([
                ("Total", providers.len().to_string()),
                (
                    "Available",
                    providers
                        .iter()
                        .filter(|v| v["available"] == true)
                        .count()
                        .to_string(),
                ),
                (
                    "Unavailable",
                    providers
                        .iter()
                        .filter(|v| v["available"] != true)
                        .map(|v| {
                            format!(
                                "{} ({})",
                                v["provider"].as_str().unwrap_or("unknown"),
                                v["error"].as_str().unwrap_or("unavailable")
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(", "),
                ),
            ]),
        )),
        Err(e) => sections.push(section("Providers", entries([("Error", e.to_string())]))),
    }
    let metrics = app.transport.runtime_metrics();
    sections.push(section(
        "WebSocket runtime metrics",
        metrics
            .as_object()
            .into_iter()
            .flat_map(|object| object.iter().map(|(k, v)| (k.clone(), v.to_string()))),
    ));
    let (git, gh) = tokio::join!(
        tool("git", &["-c", "core.fsmonitor=false", "--version"]),
        tool("gh", &["--version"])
    );
    sections.push(section("Tools", entries([("git", git), ("gh", gh)])));
    let path = crate::daemon_control::daemon_log_path(&app.home);
    sections.push(format!(
        "Daemon log tail\n  Path: {}\n{}",
        path.display(),
        match tail(&path).await {
            Ok(value) if value.is_empty() => "  No log lines found".into(),
            Ok(value) => value,
            Err(e) => format!("  Error: {e}"),
        }
    ));
    Ok(redact(&sections.join("\n\n"), listen.as_deref().as_slice()))
}
async fn tool(name: &str, args: &[&str]) -> String {
    let result = async {
        let mut command = tokio::process::Command::new(name);
        command
            .args(args)
            .kill_on_drop(true)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = command.spawn()?;
        let out = child.stdout.take().context("Missing tool output")?;
        let err = child.stderr.take().context("Missing tool error output")?;
        let (stdout, stderr, status) = tokio::join!(drain_tool(out), drain_tool(err), child.wait());
        let (stdout, stderr, status) = (stdout?, stderr?, status?);
        let data = if stdout.is_empty() { &stderr } else { &stdout };
        let mut text = String::from_utf8_lossy(data).trim().to_owned();
        if !status.success() {
            text = format!("error: {status}: {text}");
        }
        Ok::<_, anyhow::Error>(text)
    };
    match tokio::time::timeout(Duration::from_secs(3), result).await {
        Ok(Ok(value)) => value,
        Ok(Err(e)) => format!("error: {e}"),
        Err(_) => "error: command timed out".into(),
    }
}
async fn drain_tool(mut input: impl tokio::io::AsyncRead + Unpin) -> Result<Vec<u8>> {
    let mut buffer = [0u8; 4096];
    let mut retained = Vec::with_capacity(512);
    loop {
        let count = input.read(&mut buffer).await?;
        if count == 0 {
            break;
        }
        let keep = count.min(512 - retained.len());
        retained.extend_from_slice(&buffer[..keep]);
    }
    Ok(retained)
}
pub(super) async fn tail(path: &Path) -> Result<String> {
    let mut file = tokio::fs::File::open(path).await?;
    let length = file.metadata().await?.len();
    let size = length.min(64 * 1024);
    file.seek(std::io::SeekFrom::Start(length - size)).await?;
    let mut data = Vec::with_capacity(size as usize);
    file.take(size).read_to_end(&mut data).await?;
    let text = String::from_utf8_lossy(&data);
    let lines = text.lines().filter(|l| !l.is_empty()).collect::<Vec<_>>();
    Ok(lines[lines.len().saturating_sub(80)..]
        .iter()
        .map(|l| format!("  {l}"))
        .collect::<Vec<_>>()
        .join("\n"))
}
pub(super) fn redact(value: &str, sensitive: &[&str]) -> String {
    use std::sync::LazyLock;
    static PATTERNS: LazyLock<[regex::Regex; 3]> = LazyLock::new(|| {
        [
        regex::Regex::new(r"(?i)(?:psess|paseo|relay)://\S+").unwrap(),
        regex::Regex::new(r#"(?i)([?&#](?:password|token|secret|key|publicKey|daemonPublicKeyB64|offer|connect)=)[^&\s\"']+"#).unwrap(),
        regex::Regex::new(r#"(?i)((?:password|token|secret|authorization|api[_-]?key|daemonPublicKeyB64|relayKey|relay(?:Public)?Endpoint)[\"']?\s*[:=]\s*)(\"[^\"]+\"|'[^']+'|[^\s,}]+)"#).unwrap(),
    ]
    });
    let mut value = value.to_owned();
    for secret in sensitive.iter().filter(|s| !s.is_empty()) {
        value = value.replace(secret, "[redacted]");
    }
    value = PATTERNS[0]
        .replace_all(&value, "psess://[redacted]")
        .into_owned();
    for pattern in &PATTERNS[1..] {
        value = pattern.replace_all(&value, "${1}[redacted]").into_owned();
    }
    value
}
