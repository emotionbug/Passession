#![cfg(target_os = "linux")]

use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

const PSESS: &str = env!("CARGO_BIN_EXE_psess");

// The inherited PATH contains only this fixture. No command may contact the
// real user manager or write to the real HOME, XDG config, or daemon data.
const SYSTEMCTL: &str = r#"#!/bin/sh
set -eu
[ "$1" = --user ]
shift
printf '%s\n' "$*" >> "$FIXTURE/calls"
[ "$FIXTURE_SYSTEMD" = yes ] || exit 1
units="$XDG_CONFIG_HOME/systemd/user"
case "$1" in
    show-environment|daemon-reload) ;;
    list-unit-files)
        for path in "$units"/*.service; do
            if [ -f "$path" ]; then printf '%s disabled\n' "${path##*/}"; fi
        done ;;
    show)
        for unit; do
            case "$unit" in *.service) break ;; esac
        done
        path="$units/$unit"
        [ -f "$path" ] || exit 1
        if [ "$unit" = custom-psess.service ] && [ ! -f "$units/$unit.d/zz-psess-managed.conf" ]; then
            entry="$FIXTURE/runtime/psess"
            args="daemon run --home $FIXTURE_HOME"
        else
            entry=$(/usr/bin/find "$PSESS_INSTALLATIONS_DIR" -path '*/bin/psess' -type f)
            args="__launcher --home $FIXTURE_HOME"
        fi
        printf 'Id=%s\nType=exec\nLoadState=loaded\nFragmentPath=%s\nExecStart={ path=%s ; argv[]=%s %s ; }\nNeedDaemonReload=no\n' "$unit" "$path" "$entry" "$entry" "$args" ;;
    is-enabled) [ -f "$FIXTURE/enabled-$2" ] ;;
    enable) : > "$FIXTURE/enabled-$2" ;;
    start)
        [ "$2" = --no-block ]
        entry=$(/usr/bin/find "$PSESS_INSTALLATIONS_DIR" -path '*/bin/psess' -type f)
        "$entry" __launcher --home "$FIXTURE_HOME" </dev/null >"$FIXTURE/service-log" 2>&1 & ;;
    *) exit 2 ;;
esac
"#;

struct Fixture {
    root: tempfile::TempDir,
    home: PathBuf,
    runtime: PathBuf,
    systemd: bool,
}

impl Fixture {
    fn new(systemd: bool) -> Self {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("daemon home");
        let runtime = root.path().join("runtime");
        fs::create_dir(&home).unwrap();
        fs::create_dir(&runtime).unwrap();
        fs::write(
            runtime.join("paseo-runtime.json"),
            b"{\"installationKind\":\"desktop-bundled\"}",
        )
        .unwrap();
        fs::write(runtime.join("complete-runtime-asset"), b"independent copy").unwrap();
        let image = runtime.join("psess");
        if fs::hard_link(PSESS, &image).is_err() {
            fs::copy(PSESS, &image).unwrap();
        }
        fs::write(
            home.join("config.json"),
            serde_json::to_vec(&json!({"daemon":{
                "listen":"127.0.0.1:0", "mcp":{"enabled":false},
                "serviceProxy":{"enabled":false}, "tray":false
            }}))
            .unwrap(),
        )
        .unwrap();
        let bin = root.path().join("bin");
        fs::create_dir(&bin).unwrap();
        fs::write(bin.join("systemctl"), SYSTEMCTL).unwrap();
        fs::set_permissions(bin.join("systemctl"), fs::Permissions::from_mode(0o700)).unwrap();
        // Agent creation checks Git context even for the development provider.
        // Allow that one executable without exposing the real systemctl.
        std::os::unix::fs::symlink(which::which("git").unwrap(), bin.join("git")).unwrap();
        Self {
            root,
            home,
            runtime,
            systemd,
        }
    }

    fn cli(&self) -> Command {
        let mut command = Command::new(PSESS);
        command
            .env_clear()
            .env("HOME", self.root.path())
            .env("XDG_CONFIG_HOME", self.root.path().join("config"))
            .env("PATH", self.root.path().join("bin"))
            .env("FIXTURE", self.root.path())
            .env("FIXTURE_HOME", &self.home)
            .env("FIXTURE_SYSTEMD", if self.systemd { "yes" } else { "no" })
            .env(
                "PSESS_INSTALLATIONS_DIR",
                self.root.path().join("installations"),
            )
            .current_dir(self.root.path());
        command
    }

    fn command(&self, action: &str) -> Command {
        let mut command = self.cli();
        command
            .args(["daemon", action, "--json", "--home"])
            .arg(&self.home);
        command
    }

    fn ensure(&self, bootstrap: bool) -> Command {
        let mut command = self.command("ensure");
        if bootstrap {
            command.arg("--runtime").arg(&self.runtime);
        }
        command
    }

    fn selection(&self) -> Value {
        let pointer = read_json(&self.home.join("native-installation.json"));
        read_json(&Path::new(pointer["root"].as_str().unwrap()).join("installation.json"))
    }

    fn units(&self) -> PathBuf {
        self.root.path().join("config/systemd/user")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self
            .command("stop")
            .args(["--timeout", "3", "--force"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn success(output: Output) -> Value {
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("CLI output must be JSON")
}

fn direct_access(
    fixture: &Fixture,
    home: &Path,
    input: Option<&[u8]>,
    env: &[(&str, &str)],
) -> Output {
    let mut command = fixture.cli();
    command
        .args(["daemon", "direct-access", "--json", "--home"])
        .arg(home)
        .envs(env.iter().copied())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(input) = input {
        let mut child = command
            .arg("--apply-stdin")
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        child.wait_with_output().unwrap()
    } else {
        command.output().unwrap()
    }
}

fn direct_access_error(output: Output, code: &str) {
    assert!(!output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["error"]["code"], code, "{error}");
}

#[test]
fn direct_access_fresh_home_stays_loopback_and_uninitialized() {
    let fixture = Fixture::new(false);
    let home = fixture.root.path().join("not-created");
    let expected = json!({
        "listen":"127.0.0.1:6767","network":false,"passwordSet":false,
        "listenOverridden":false,"passwordOverridden":false
    });
    assert_eq!(success(direct_access(&fixture, &home, None, &[])), expected);
    assert_eq!(
        success(direct_access(
            &fixture,
            &home,
            Some(br#"{"mode":"unchanged"}"#),
            &[]
        )),
        expected
    );
    direct_access_error(
        direct_access(&fixture, &home, Some(br#"{"mode":"network"}"#), &[]),
        "DIRECT_ACCESS_PASSWORD_REQUIRED",
    );
    assert!(!home.exists());
    direct_access_error(
        fixture
            .cli()
            .args(["daemon", "direct-access", "--json", "--host", "127.0.0.1:1"])
            .output()
            .unwrap(),
        "LOCAL_OPERATION",
    );
}

#[test]
fn direct_access_saves_both_fields_and_preserves_the_password_and_tcp_port() {
    let fixture = Fixture::new(false);
    let path = fixture.home.join("config.json");
    let mut config = read_json(&path);
    config["daemon"]["listen"] = json!("[::1]:7681");
    fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    assert_eq!(
        success(direct_access(&fixture, &fixture.home, None, &[]))["network"],
        false
    );

    let password = " meaningful 🥚 spaces ";
    let input = serde_json::to_vec(&json!({"mode":"network","password":password})).unwrap();
    let network = success(direct_access(&fixture, &fixture.home, Some(&input), &[]));
    assert_eq!(
        network,
        json!({
            "listen":"0.0.0.0:7681","network":true,"passwordSet":true,
            "listenOverridden":false,"passwordOverridden":false
        })
    );
    assert_eq!(
        success(direct_access(&fixture, &fixture.home, None, &[])),
        network
    );
    let saved = read_json(&path);
    let hash = saved["daemon"]["auth"]["password"].as_str().unwrap();
    assert!(bcrypt::verify(password, hash).unwrap());
    assert_eq!(saved["daemon"]["mcp"], config["daemon"]["mcp"]);
    assert!(!fs::read_to_string(&path).unwrap().contains(password));

    let local = success(direct_access(
        &fixture,
        &fixture.home,
        Some(br#"{"mode":"local"}"#),
        &[],
    ));
    assert_eq!(local["listen"], "127.0.0.1:7681");
    assert_eq!(local["network"], false);
    assert_eq!(local["passwordSet"], true);
    assert_eq!(read_json(&path)["daemon"]["auth"]["password"], hash);

    let restored = success(direct_access(
        &fixture,
        &fixture.home,
        Some(br#"{"mode":"network"}"#),
        &[],
    ));
    assert_eq!(restored, network);
    assert_eq!(read_json(&path)["daemon"]["auth"]["password"], hash);
}

#[test]
fn direct_access_custom_accepts_only_ip_endpoints_and_protects_non_loopback_addresses() {
    let fixture = Fixture::new(false);
    let path = fixture.home.join("config.json");
    let original = fs::read(&path).unwrap();
    for listen in [
        "daemon.example:7676",
        "127.0.0.1:0",
        "[::1]:65536",
        "::1:7676",
        "[fe80::1%3]:7676",
        "unix:///tmp/example.sock",
    ] {
        let input = serde_json::to_vec(&json!({"mode":"custom","listen":listen})).unwrap();
        direct_access_error(
            direct_access(&fixture, &fixture.home, Some(&input), &[]),
            "DIRECT_ACCESS_INVALID_LISTEN",
        );
    }
    direct_access_error(
        direct_access(
            &fixture,
            &fixture.home,
            Some(br#"{"mode":"custom","listen":"192.0.2.1:7676"}"#),
            &[],
        ),
        "DIRECT_ACCESS_PASSWORD_REQUIRED",
    );
    assert_eq!(fs::read(&path).unwrap(), original);
    let result = success(direct_access(
        &fixture,
        &fixture.home,
        Some(br#"{"mode":"custom","listen":"[::ffff:127.0.0.1]:7676"}"#),
        &[],
    ));
    assert_eq!(result["network"], false);
    assert_eq!(result["passwordSet"], false);
    assert_eq!(read_json(&path)["daemon"]["listen"], "[::ffff:127.0.0.1]:7676");
}

#[test]
fn direct_access_errors_leave_non_tcp_and_invalid_config_intact() {
    let fixture = Fixture::new(false);
    let path = fixture.home.join("config.json");
    let persisted = br#"{"daemon":{"listen":"unix:///private/psess:9876.sock"}}"#;
    fs::write(&path, persisted).unwrap();
    let read = success(direct_access(&fixture, &fixture.home, None, &[]));
    assert_eq!(read["listen"], "unix:///private/psess:9876.sock");
    assert_eq!(read["network"], Value::Null);
    for (input, code) in [
        (
            br#"{"mode":"network","password":"should-not-save"}"#.as_slice(),
            "DIRECT_ACCESS_UNSUPPORTED_LISTEN",
        ),
        (
            br#"{"mode":"local"}"#.as_slice(),
            "DIRECT_ACCESS_UNSUPPORTED_LISTEN",
        ),
        (
            br#"{"mode":"custom","listen":"127.0.0.1:9999"}"#.as_slice(),
            "DIRECT_ACCESS_UNSUPPORTED_LISTEN",
        ),
        (
            br#"{"mode":"unchanged","password":null}"#.as_slice(),
            "DIRECT_ACCESS_INPUT",
        ),
        (
            br#"{"mode":"unchanged","password":"  \t"}"#.as_slice(),
            "DIRECT_ACCESS_INVALID_PASSWORD",
        ),
        (
            br#"{"mode":"unchanged","password":"sample\u0000value"}"#.as_slice(),
            "DIRECT_ACCESS_INVALID_PASSWORD",
        ),
        (
            br#"{"mode":"should-not-leak","password":"private-plaintext"}"#.as_slice(),
            "DIRECT_ACCESS_INPUT",
        ),
    ] {
        let output = direct_access(&fixture, &fixture.home, Some(input), &[]);
        assert!(!String::from_utf8_lossy(&output.stderr).contains("private-plaintext"));
        assert!(!String::from_utf8_lossy(&output.stderr).contains("should-not-leak"));
        direct_access_error(output, code);
        assert_eq!(fs::read(&path).unwrap(), persisted.as_slice());
    }
    let too_long =
        serde_json::to_vec(&json!({"mode":"unchanged","password":"é".repeat(37)})).unwrap();
    direct_access_error(
        direct_access(&fixture, &fixture.home, Some(&too_long), &[]),
        "DIRECT_ACCESS_INVALID_PASSWORD",
    );
    assert_eq!(fs::read(&path).unwrap(), persisted.as_slice());
    let password_only = success(direct_access(
        &fixture,
        &fixture.home,
        Some(br#"{"mode":"unchanged","password":"socket password"}"#),
        &[],
    ));
    assert_eq!(password_only["listen"], read["listen"]);
    assert_eq!(password_only["network"], Value::Null);
    assert_eq!(password_only["passwordSet"], true);
    assert_eq!(read_json(&path)["daemon"]["listen"], read["listen"]);

    let invalid_cost = format!("$2b$00${}", ".".repeat(53));
    let invalid_password = serde_json::to_vec(&json!({
        "daemon":{"listen":"6767", "auth":{"password":invalid_cost}}
    }))
    .unwrap();
    fs::write(&path, &invalid_password).unwrap();
    direct_access_error(
        direct_access(&fixture, &fixture.home, Some(br#"{"mode":"network"}"#), &[]),
        "DIRECT_ACCESS_PASSWORD_REQUIRED",
    );
    assert_eq!(fs::read(&path).unwrap(), invalid_password);

    let corrupt = br#"{"daemon":{"auth":{"password":"private-malformed-hash"}}}"#;
    fs::write(&path, corrupt).unwrap();
    let output = direct_access(&fixture, &fixture.home, None, &[]);
    assert!(!String::from_utf8_lossy(&output.stderr).contains("private-malformed-hash"));
    direct_access_error(output, "DIRECT_ACCESS_CONFIG");
    assert_eq!(fs::read(&path).unwrap(), corrupt.as_slice());
}

#[test]
fn direct_access_reports_overrides_without_saving_them_or_counting_env_auth_as_durable() {
    let fixture = Fixture::new(false);
    let path = fixture.home.join("config.json");
    let persisted = br#"{"daemon":{}}"#;
    fs::write(&path, persisted).unwrap();
    let password_env = [("PSESS_PASSWORD", "env password"), ("PORT", "9091")];
    let state = success(direct_access(&fixture, &fixture.home, None, &password_env));
    assert_eq!(state["listen"], "127.0.0.1:9091");
    assert_eq!(state["listenOverridden"], false); // PORT is a fallback, not an override.
    assert_eq!(state["passwordSet"], true);
    assert_eq!(state["passwordOverridden"], true);
    direct_access_error(
        direct_access(
            &fixture,
            &fixture.home,
            Some(br#"{"mode":"network"}"#),
            &password_env,
        ),
        "DIRECT_ACCESS_PASSWORD_REQUIRED",
    );
    direct_access_error(
        direct_access(
            &fixture,
            &fixture.home,
            Some(br#"{"mode":"unchanged","password":"new password"}"#),
            &password_env,
        ),
        "DIRECT_ACCESS_PASSWORD_OVERRIDDEN",
    );

    let listen_env = [
        ("PSESS_LISTEN", "desktop.example:9876"),
        ("PSESS_PASSWORD", " \t"),
    ];
    let state = success(direct_access(&fixture, &fixture.home, None, &listen_env));
    assert_eq!(state["listen"], "desktop.example:9876");
    assert_eq!(state["network"], true);
    assert_eq!(state["listenOverridden"], true);
    assert_eq!(state["passwordOverridden"], false);
    direct_access_error(
        direct_access(
            &fixture,
            &fixture.home,
            Some(br#"{"mode":"local"}"#),
            &listen_env,
        ),
        "DIRECT_ACCESS_LISTEN_OVERRIDDEN",
    );
    assert_eq!(fs::read(&path).unwrap(), persisted.as_slice());
    let local = success(direct_access(
        &fixture,
        &fixture.home,
        Some(br#"{"mode":"local"}"#),
        &password_env,
    ));
    assert_eq!(local["listen"], "127.0.0.1:9091");
    let saved = read_json(&path);
    assert_eq!(saved["daemon"]["listen"], local["listen"]);
    assert!(saved["daemon"].get("auth").is_none());
}

#[test]
fn direct_access_uses_the_live_service_environment_not_the_callers() {
    let fixture = Fixture::new(true);
    let path = fixture.home.join("config.json");
    let before = fs::read(&path).unwrap();
    success(
        fixture
            .ensure(true)
            .env("PSESS_LISTEN", "localhost:0")
            .output()
            .unwrap(),
    );
    let status = success(direct_access(&fixture, &fixture.home, None, &[]));
    assert_eq!(status["listen"], "localhost:0");
    assert_eq!(status["network"], false);
    assert_eq!(status["listenOverridden"], true);
    direct_access_error(
        direct_access(&fixture, &fixture.home, Some(br#"{"mode":"local"}"#), &[]),
        "DIRECT_ACCESS_LISTEN_OVERRIDDEN",
    );
    assert_eq!(fs::read(&path).unwrap(), before);
}

#[test]
fn running_unmanaged_daemon_is_not_adopted_or_changed() {
    let fixture = Fixture::new(true);
    let started = success(fixture.command("start").output().unwrap());
    let previous_credential = fs::read(fixture.home.join("local-credential")).unwrap();
    let seen = success(fixture.ensure(false).output().unwrap());
    assert_eq!(seen["state"], "running");
    assert_eq!(seen["pid"], started["pid"]);
    assert_eq!(
        fs::read(fixture.home.join("local-credential")).unwrap(),
        previous_credential
    );
    for path in [
        fixture.home.join("native-installation.json"),
        fixture.root.path().join("calls"),
    ] {
        assert!(!path.exists(), "unexpected {}", path.display());
    }
}

#[test]
fn concurrent_first_ensures_share_one_detached_installation_and_restart_without_bundle() {
    let fixture = Fixture::new(false);
    let spawn = || {
        fixture
            .ensure(true)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let first = spawn();
    let second = spawn();
    let a = success(first.wait_with_output().unwrap());
    let b = success(second.wait_with_output().unwrap());
    assert_ne!(a["state"], b["state"]);
    assert!(matches!(
        (a["state"].as_str(), b["state"].as_str()),
        (Some("installed"), Some("running")) | (Some("running"), Some("installed"))
    ));
    assert_eq!(a["pid"], b["pid"]);
    assert_eq!(a["owner"], "detached");
    assert_eq!(b["owner"], "detached");
    let status = success(fixture.command("status").output().unwrap());
    assert_eq!(status["pid"], a["pid"]);
    assert_eq!(status["owner"], "detached");
    let selection = fixture.selection();
    let runtime = Path::new(selection["active"]["root"].as_str().unwrap());
    assert_eq!(
        fs::read(runtime.join("complete-runtime-asset")).unwrap(),
        b"independent copy"
    );
    let runtimes = runtime.parent().unwrap();
    assert_eq!(fs::read_dir(runtimes).unwrap().count(), 1);
    fs::remove_dir_all(&fixture.runtime).unwrap();
    success(fixture.command("stop").output().unwrap());
    let restarted = success(fixture.ensure(false).output().unwrap());
    assert_eq!(restarted["state"], "started");
    assert_eq!(restarted["owner"], "detached");
    assert_ne!(restarted["pid"], a["pid"]);
    assert_eq!(fixture.selection(), selection);
}

#[test]
fn direct_access_saved_listen_is_used_on_managed_service_restart() {
    let fixture = Fixture::new(true);
    let path = fixture.home.join("config.json");
    let mut config = read_json(&path);
    config["daemon"]["listen"] = json!("localhost:0");
    fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    let started = success(fixture.ensure(true).output().unwrap());
    assert_eq!(started["state"], "installed");
    assert_eq!(started["owner"], "systemd-user");
    assert!(
        started["listen"]
            .as_str()
            .unwrap()
            .starts_with("localhost:")
    );
    let unit = fixture.units().join("psess.service");
    let content = fs::read_to_string(&unit).unwrap();
    let selection = fixture.selection();
    assert!(content.contains(selection["control"]["path"].as_str().unwrap()));
    assert!(content.contains("__launcher --home"));
    assert!(fixture.root.path().join("enabled-psess.service").exists());
    success(fixture.command("stop").output().unwrap());
    let saved = success(direct_access(
        &fixture,
        &fixture.home,
        Some(br#"{"mode":"local"}"#),
        &[("PSESS_LISTEN", "192.0.2.1:1")],
    ));
    assert_eq!(saved["listen"], "127.0.0.1:0");
    assert_eq!(saved["listenOverridden"], false);
    let restarted = success(fixture.ensure(false).output().unwrap());
    assert_eq!(restarted["state"], "started");
    assert_eq!(restarted["owner"], "systemd-user");
    assert!(
        restarted["listen"]
            .as_str()
            .unwrap()
            .starts_with("127.0.0.1:")
    );
    let calls = fs::read_to_string(fixture.root.path().join("calls")).unwrap();
    assert_eq!(
        calls
            .lines()
            .filter(|s| *s == "enable psess.service")
            .count(),
        1
    );
    assert_eq!(
        calls
            .lines()
            .filter(|s| *s == "start --no-block psess.service")
            .count(),
        2
    );
    assert_eq!(fs::read_to_string(unit).unwrap(), content);
}

#[test]
fn existing_systemd_unit_for_home_is_reused_without_overwriting_original() {
    let fixture = Fixture::new(true);
    fs::create_dir_all(fixture.units()).unwrap();
    let unit = fixture.units().join("custom-psess.service");
    let original = format!(
        "[Service]\nExecStart={} daemon run --home \"{}\"\n",
        fixture.runtime.join("psess").display(),
        fixture.home.display()
    );
    fs::write(&unit, &original).unwrap();
    let started = success(fixture.ensure(true).output().unwrap());
    assert_eq!(started["owner"], "systemd-user");
    assert_eq!(
        fixture.selection()["registration"]["unit"],
        "custom-psess.service"
    );
    assert_eq!(fs::read_to_string(unit).unwrap(), original);
    assert!(!fixture.units().join("psess.service").exists());
    assert!(
        fixture
            .units()
            .join("custom-psess.service.d/zz-psess-managed.conf")
            .exists()
    );
}

#[test]
fn running_desktop_supervisor_is_observed_without_adopting_or_interrupting_it() {
    let fixture = Fixture::new(true);
    let started = success(
        fixture
            .command("start")
            .env("PSESS_NODE_ENV", "development")
            .output()
            .unwrap(),
    );
    let agent = success(
        fixture
            .cli()
            .args([
                "run",
                "emit synthetic plan approval",
                "--no-wait",
                "--provider",
                "mock",
                "--json",
                "--home",
            ])
            .arg(&fixture.home)
            .output()
            .unwrap(),
    );
    let lock_path = fixture.home.join("psess.pid");
    let mut lock = read_json(&lock_path);
    lock["desktopManaged"] = Value::Bool(true);
    // Leave the inode intact so the running supervisor retains its lease.
    fs::write(&lock_path, serde_json::to_vec(&lock).unwrap()).unwrap();
    let profile = ["local-credential", "server-id", "config.json"]
        .map(|name| (name, fs::read(fixture.home.join(name)).unwrap()));
    let observe = |bootstrap| {
        let seen = success(fixture.ensure(bootstrap).output().unwrap());
        assert_eq!(seen["state"], "running");
        assert_eq!(seen["owner"], "desktop-legacy");
        assert_eq!(seen["pid"], started["pid"]);
        assert_eq!(seen["listen"], started["listen"]);
        assert!(seen.get("migration").is_none());
        assert_eq!(read_json(&lock_path), lock);
        for (name, before) in &profile {
            assert_eq!(
                &fs::read(fixture.home.join(name)).unwrap(),
                before,
                "{name}"
            );
        }
        for name in [
            ".native-ensure.lock",
            "native-installation.json",
            "native-update-operation.json",
            "native-update-history",
        ] {
            assert!(!fixture.home.join(name).exists(), "unexpected {name}");
        }
        assert!(!fixture.root.path().join("calls").exists());
    };
    observe(false);
    let id = agent["agentId"].as_str().unwrap();
    let waiting = success(
        fixture
            .cli()
            .args(["wait", id, "--timeout", "5s", "--json", "--home"])
            .arg(&fixture.home)
            .output()
            .unwrap(),
    );
    assert_eq!(waiting["status"], "permission");
    success(
        fixture
            .cli()
            .args(["stop", id, "--json", "--home"])
            .arg(&fixture.home)
            .output()
            .unwrap(),
    );
    observe(true);
}

#[test]
fn default_install_ignores_a_previous_home_and_rejects_a_changed_identity() {
    let mut fixture = Fixture::new(true);
    fixture.home = fixture.root.path().join(".psess");
    let previous = fixture.root.path().join(".paseo");
    fs::create_dir(&previous).unwrap();
    let old_files = [
        ("server-id", "srv_previous\n"),
        ("paseo.pid", "not a valid lock"),
        ("config.json", "not valid JSON"),
    ];
    for (name, contents) in old_files {
        fs::write(previous.join(name), contents).unwrap();
    }
    // cli() clears the inherited environment. The fixture's systemd service
    // runs in the foreground, so the isolated listen override reaches it.
    let mut ensure = fixture.cli();
    ensure
        .args(["daemon", "ensure", "--json", "--runtime"])
        .arg(&fixture.runtime)
        .env("PSESS_LISTEN", "127.0.0.1:0")
        .env("PSESS_SERVICE_PROXY_ENABLED", "false");
    let started = success(ensure.output().unwrap());
    assert_eq!(started["state"], "installed");
    assert_eq!(started["owner"], "systemd-user");
    let identity = fixture.home.join("server-id");
    let server = fs::read_to_string(&identity).unwrap();
    assert_ne!(server.trim(), "srv_previous");
    let selection = fixture.selection();
    assert_eq!(selection["serverId"], server.trim());
    let lock = read_json(&fixture.home.join("psess.pid"));
    assert_eq!(lock["serverId"], server.trim());
    assert_eq!(lock["pid"], started["pid"]);

    success(fixture.command("stop").output().unwrap());
    fs::write(&identity, "srv_previous\n").unwrap();
    let refused = ensure.output().unwrap();
    assert!(!refused.status.success());
    let failure: Value = serde_json::from_slice(&refused.stdout).unwrap();
    assert_eq!(failure["state"], "failed");
    assert!(
        failure["error"]
            .as_str()
            .unwrap()
            .contains("server identity")
    );
    assert_eq!(fixture.selection(), selection);
    assert_eq!(fs::read_to_string(identity).unwrap(), "srv_previous\n");
    for (name, contents) in old_files {
        assert_eq!(fs::read_to_string(previous.join(name)).unwrap(), contents);
    }
}

#[test]
fn missing_first_run_runtime_has_a_structured_failure() {
    let fixture = Fixture::new(false);
    let output = fixture.ensure(false).output().unwrap();
    assert!(!output.status.success());
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["state"], "failed");
    assert!(value["error"].as_str().unwrap().contains("--runtime"));
}
