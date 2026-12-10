//! The only place settings code touches the common translation utility.
//!
//! Catalog keys (`settings.*`, `providerUsage.*`, …) come from the shared
//! `packages/gui/resources/locales/{en,ko}.json` catalogs through `crate::common`.
//! The Flutter port hardcoded a few English labels (host configuration, hub
//! access, daemon errors); those live in [`LOCAL`] with their Korean text under
//! the `settingsNative.` prefix so both locales stay complete.

/// The resolved catalog language (`preferences.language`, `system` through the OS locale).
pub fn is_korean() -> bool {
    crate::common::locale_tag() == "ko"
}

/// Translate `key`.
pub fn t(key: &str) -> String {
    if let Some(text) = local(key) {
        return text.to_string();
    }
    crate::common::tr(key)
}

/// Translate `key` with `{{name}}` arguments. A `count` argument selects the
/// catalog's `_one`/`_other` plural form in the common utility.
pub fn ta(key: &str, args: &[(&str, &str)]) -> String {
    if let Some(text) = local(key) {
        let mut out = text.to_string();
        for (name, value) in args {
            out = out.replace(&format!("{{{{{name}}}}}"), value);
        }
        return out;
    }
    crate::common::tr_args(key, args)
}

/// A localized `message` followed by the raw diagnostic `raw` as a secondary
/// "Details: …" line (omitted when empty or identical).
pub fn with_detail(message: &str, raw: &str) -> String {
    let raw = raw.trim();
    if raw.is_empty() || raw == message {
        message.to_string()
    } else {
        format!(
            "{message}\n{}",
            crate::common::tr_args("pairing.direct.errors.details", &[("detail", raw)])
        )
    }
}

fn local(key: &str) -> Option<&'static str> {
    if !key.starts_with("settingsNative.") {
        return None;
    }
    let korean = is_korean();
    LOCAL
        .iter()
        .find(|(k, _, _)| *k == key)
        .map(|(_, en, ko)| if korean { *ko } else { *en })
}

/// (key, English, Korean)
const LOCAL: &[(&str, &str, &str)] = &[
    ("settingsNative.saving", "Saving…", "저장 중…"),
    ("settingsNative.required", "Required", "필수 항목입니다"),
    (
        "settingsNative.positiveInteger",
        "Enter a positive whole number",
        "양의 정수를 입력하세요",
    ),
    (
        "settingsNative.useNameValue",
        "Use NAME=value",
        "NAME=value 형식을 사용하세요",
    ),
    (
        "settingsNative.useKeyValue",
        "Use key=value",
        "key=value 형식을 사용하세요",
    ),
    ("settingsNative.serverId", "Server ID", "서버 ID"),
    (
        "settingsNative.grantedPermissions",
        "Granted permissions: {{permissions}}",
        "부여된 권한: {{permissions}}",
    ),
    (
        "settingsNative.readOnlyConfig",
        "This connection is read-only for daemon configuration.",
        "이 연결은 데몬 구성을 읽기만 할 수 있습니다.",
    ),
    (
        "settingsNative.noManagePermission",
        "This connection does not have daemon.manage permission.",
        "이 연결에는 daemon.manage 권한이 없습니다.",
    ),
    (
        "settingsNative.hostDiagnostics",
        "Host diagnostics",
        "호스트 진단",
    ),
    (
        "settingsNative.relayEnabled",
        "Relay enabled",
        "릴레이 사용",
    ),
    (
        "settingsNative.relayEnabledHint",
        "Relay lets paired devices connect from anywhere. Pairing traffic is end-to-end encrypted.",
        "릴레이를 사용하면 페어링한 기기가 어디에서나 연결할 수 있습니다. 페어링 트래픽은 종단 간 암호화됩니다.",
    ),
    (
        "settingsNative.relayOffTitle",
        "Turn off relay?",
        "릴레이를 끌까요?",
    ),
    (
        "settingsNative.relayOffMessage",
        "Paired devices and relay connections will disconnect, including this app if it connects through the relay.",
        "페어링한 기기와 릴레이 연결이 끊어집니다. 이 앱이 릴레이로 연결되어 있다면 이 앱도 끊어집니다.",
    ),
    (
        "settingsNative.relayOffAction",
        "Turn off relay",
        "릴레이 끄기",
    ),
    (
        "settingsNative.requireProtectedRelay",
        "Require protected relay security",
        "보호된 릴레이 보안 필수",
    ),
    (
        "settingsNative.requireProtectedRelayHint",
        "Refuse relay clients that do not use protected security.",
        "보호된 보안을 사용하지 않는 릴레이 클라이언트를 거부합니다.",
    ),
    (
        "settingsNative.requireProtectedTitle",
        "Require protected relay security?",
        "보호된 릴레이 보안을 필수로 할까요?",
    ),
    (
        "settingsNative.requireProtectedMessage",
        "Relay clients without protected security will disconnect and cannot reconnect until they are updated.",
        "보호된 보안을 지원하지 않는 릴레이 클라이언트는 연결이 끊어지며 업데이트하기 전까지 다시 연결할 수 없습니다.",
    ),
    (
        "settingsNative.requireProtectedAction",
        "Require",
        "필수로 설정",
    ),
    ("settingsNative.useConnection", "Use", "사용"),
    (
        "settingsNative.editConnection",
        "Edit connection",
        "연결 편집",
    ),
    ("settingsNative.activeConnection", "Active", "사용 중"),
    (
        "settingsNative.noConnections",
        "No saved connections",
        "저장된 연결이 없습니다",
    ),
    (
        "settingsNative.addConnection",
        "Add connection",
        "연결 추가",
    ),
    (
        "settingsNative.addConnectionHint",
        "Reach this host another way: direct, relay or SSH.",
        "직접 연결, 릴레이 또는 SSH 등 다른 방법으로 이 호스트에 연결합니다.",
    ),
    ("settingsNative.showQrCode", "Show QR code", "QR 코드 표시"),
    (
        "settingsNative.scrollbackLines",
        "{{count}} lines",
        "{{count}}줄",
    ),
    (
        "settingsNative.networkLimits",
        "Network and Git limits",
        "네트워크 및 Git 제한",
    ),
    (
        "settingsNative.networkLimitsHint",
        "Allowed hostnames, trusted proxies, CORS origins and Git process limits.",
        "허용 호스트 이름, 신뢰할 수 있는 프록시, CORS 출처 및 Git 프로세스 제한입니다.",
    ),
    (
        "settingsNative.hostnames",
        "Allowed hostnames (one per line; * permits all)",
        "허용 호스트 이름 (한 줄에 하나, *는 모두 허용)",
    ),
    (
        "settingsNative.trustedProxies",
        "Trusted proxies (one per line; * trusts all)",
        "신뢰할 수 있는 프록시 (한 줄에 하나, *는 모두 신뢰)",
    ),
    (
        "settingsNative.corsOrigins",
        "Allowed CORS origins",
        "허용 CORS 출처",
    ),
    (
        "settingsNative.gitRate",
        "Git processes per second",
        "초당 Git 프로세스 수",
    ),
    (
        "settingsNative.gitConcurrency",
        "Concurrent Git processes",
        "동시 Git 프로세스 수",
    ),
    (
        "settingsNative.catalogTimeout",
        "Catalog refresh timeout (ms)",
        "카탈로그 새로 고침 제한 시간 (ms)",
    ),
    (
        "settingsNative.reloadConfig",
        "Reload configuration from disk",
        "디스크에서 구성 다시 불러오기",
    ),
    (
        "settingsNative.reloadConfigHint",
        "Shows paths applied, restart-required and controlled by overrides.",
        "적용된 경로, 재시작이 필요한 경로, 재정의로 제어되는 경로를 보여 줍니다.",
    ),
    (
        "settingsNative.configReload",
        "Configuration reload",
        "구성 다시 불러오기",
    ),
    (
        "settingsNative.reloadNoChanges",
        "Configuration reloaded. Nothing changed.",
        "구성을 다시 불러왔습니다. 변경된 내용이 없습니다.",
    ),
    (
        "settingsNative.reloadRestartRequired",
        "Requires a daemon restart",
        "데몬을 재시작해야 적용됨",
    ),
    (
        "settingsNative.reloadOverrides",
        "Controlled by daemon launch overrides",
        "데몬 실행 재정의로 제어됨",
    ),
    ("settingsNative.reloadApplied", "Applied", "적용됨"),
    (
        "settingsNative.providerConfig",
        "{{id}} configuration",
        "{{id}} 구성",
    ),
    ("settingsNative.displayName", "Display name", "표시 이름"),
    (
        "settingsNative.commandLines",
        "Command and arguments (one per line)",
        "명령과 인수 (한 줄에 하나)",
    ),
    (
        "settingsNative.envLines",
        "Environment variables (NAME=value, one per line)",
        "환경 변수 (NAME=value, 한 줄에 하나)",
    ),
    (
        "settingsNative.paseoTools",
        "Enable Paseo tools for this provider",
        "이 프로바이더에 Paseo 도구 사용",
    ),
    (
        "settingsNative.disabledTools",
        "Disabled Paseo tool IDs (one per line)",
        "비활성화할 Paseo 도구 ID (한 줄에 하나)",
    ),
    (
        "settingsNative.archiveMerged",
        "Archive merged PR workspaces",
        "병합된 PR 워크스페이스 보관",
    ),
    (
        "settingsNative.archiveMergedHint",
        "Automatically archive clean Paseo workspaces after their pull request is merged",
        "풀 리퀘스트가 병합되면 깨끗한 Paseo 워크스페이스를 자동으로 보관합니다",
    ),
    (
        "settingsNative.terminalAgents",
        "Terminal agents",
        "터미널 에이전트",
    ),
    (
        "settingsNative.terminalHooks",
        "Enable terminal agent hooks",
        "터미널 에이전트 훅 사용",
    ),
    (
        "settingsNative.terminalHooksHint",
        "Get notifications and status from terminal agents. This installs hooks in your agent config files.",
        "터미널 에이전트의 알림과 상태를 받습니다. 에이전트 구성 파일에 훅을 설치합니다.",
    ),
    (
        "settingsNative.overview.setup",
        "Set up this host",
        "이 호스트 설정",
    ),
    (
        "settingsNative.overview.serverLocal",
        "Whether the daemon runs, who may connect and with which password, relay, restart",
        "데몬 실행, 다른 기기의 접속 허용과 비밀번호, 릴레이, 재시작",
    ),
    (
        "settingsNative.overview.serverRemote",
        "Pairing and relay, web UI, limits, restart, diagnostics",
        "페어링과 릴레이, 웹 UI, 제한, 재시작, 진단",
    ),
    (
        "settingsNative.overview.connections",
        "Active: {{connection}}",
        "사용 중인 연결: {{connection}}",
    ),
    (
        "settingsNative.overview.connectionsMany",
        "Active: {{connection}} · {{count}} saved",
        "사용 중인 연결: {{connection}} · 저장된 연결 {{count}}개",
    ),
    (
        "settingsNative.overview.peers",
        "Let this daemon's agents work on daemons on other computers",
        "이 데몬의 에이전트가 다른 컴퓨터의 데몬에서 작업하도록 연결합니다",
    ),
    (
        "settingsNative.overview.peersCount",
        "{{count}} daemons connected",
        "연결한 데몬 {{count}}개",
    ),
    (
        "settingsNative.server.direct",
        "Direct connections from other devices",
        "다른 기기에서 직접 연결",
    ),
    (
        "settingsNative.server.directElsewhere",
        "Address and password",
        "주소와 비밀번호",
    ),
    (
        "settingsNative.server.directElsewhereHint",
        "Set on the computer that runs this daemon: open Passession there and go to Settings → Daemon server. In a terminal, use paseo daemon set-password and paseo daemon config set daemon.listen.",
        "이 데몬이 실행되는 컴퓨터에서 설정합니다. 그 컴퓨터의 Passession에서 설정 → 데몬 서버를 여세요. 터미널에서는 paseo daemon set-password와 paseo daemon config set daemon.listen을 사용합니다.",
    ),
    (
        "settingsNative.server.needsConnection",
        "Connect to this host to change the rest of its server settings.",
        "이 호스트에 연결되면 나머지 서버 설정을 바꿀 수 있습니다.",
    ),
    (
        "settingsNative.server.pairing",
        "Pairing and relay",
        "페어링 및 릴레이",
    ),
    (
        "settingsNative.server.advanced",
        "Web UI, limits and restart",
        "웹 UI, 제한 및 재시작",
    ),
    (
        "settingsNative.connectionsIntro",
        "How this app reaches {{name}}. With several saved, the app uses the one marked Active.",
        "이 앱이 {{name}}에 접속하는 방법입니다. 여러 개를 저장하면 사용 중으로 표시된 연결을 씁니다.",
    ),
    (
        "settingsNative.related.title",
        "Other connections",
        "다른 연결 설정",
    ),
    (
        "settingsNative.related.server",
        "Let phones and other devices connect: pairing QR, direct address and password",
        "휴대폰이나 다른 기기에서 접속: 페어링 QR, 직접 연결 주소와 비밀번호",
    ),
    (
        "settingsNative.related.peers",
        "Let this daemon's agents work on a daemon on another computer",
        "이 데몬의 에이전트가 다른 컴퓨터의 데몬에서 작업하도록 연결",
    ),
    (
        "settingsNative.peers.intro",
        "Connect {{name}} to daemons on other computers so its agents can start sessions and run reviewed commands there. A connection works one way: one added here lets this daemon reach the other, not the reverse.",
        "{{name}}의 에이전트가 다른 컴퓨터의 데몬에서 세션을 시작하고 승인된 명령을 실행할 수 있도록 데몬을 연결합니다. 연결은 한 방향입니다. 여기서 추가하면 이 데몬에서 상대 데몬으로만 접근합니다.",
    ),
    (
        "settingsNative.peers.needsConnection",
        "Connect to this host to see and change its daemon connections.",
        "이 호스트에 연결되면 데몬 간 연결을 보고 바꿀 수 있습니다.",
    ),
    (
        "settingsNative.peers.outbound",
        "Daemons this daemon connects to",
        "이 데몬이 연결하는 데몬",
    ),
    (
        "settingsNative.peers.unsupported",
        "This daemon version cannot connect to other daemons. Update the daemon.",
        "이 데몬 버전은 다른 데몬에 연결할 수 없습니다. 데몬을 업데이트하세요.",
    ),
    ("settingsNative.peers.add", "Connect a daemon", "데몬 연결"),
    (
        "settingsNative.peers.empty",
        "No daemon connected yet. You need the other daemon's pairing link, or its address and password.",
        "아직 연결한 데몬이 없습니다. 상대 데몬의 페어링 링크, 또는 주소와 비밀번호가 필요합니다.",
    ),
    (
        "settingsNative.peers.loadFailed",
        "Could not load the connected daemons",
        "연결된 데몬을 불러올 수 없습니다",
    ),
    ("settingsNative.peers.state.online", "Online", "온라인"),
    (
        "settingsNative.peers.state.connecting",
        "Connecting",
        "연결 중",
    ),
    ("settingsNative.peers.state.offline", "Offline", "오프라인"),
    ("settingsNative.peers.state.error", "Error", "오류"),
    ("settingsNative.peers.state.disabled", "Off", "사용 안 함"),
    (
        "settingsNative.peers.removeTitle",
        "Remove this daemon connection?",
        "이 데몬 연결을 제거할까요?",
    ),
    (
        "settingsNative.peers.removeMessage",
        "{{name}} is removed from this daemon's list. Agents here can no longer start sessions or run commands on it. The other daemon keeps running.",
        "{{name}} 연결을 이 데몬의 목록에서 제거합니다. 이 데몬의 에이전트는 더 이상 그 데몬에서 세션을 시작하거나 명령을 실행할 수 없습니다. 상대 데몬은 계속 실행됩니다.",
    ),
    (
        "settingsNative.peers.inbound",
        "Letting another daemon connect to this one",
        "다른 데몬이 이 데몬에 연결하려면",
    ),
    (
        "settingsNative.peers.inboundTitle",
        "This daemon's pairing link",
        "이 데몬의 페어링 링크",
    ),
    (
        "settingsNative.peers.inboundHint",
        "In the other daemon's settings, open Connected daemons → Connect a daemon and paste this link. The direct address and password from Daemon server work too.",
        "상대 데몬의 설정에서 데몬 간 연결 → 데몬 연결을 열고 이 링크를 붙여 넣습니다. 데몬 서버의 직접 연결 주소와 비밀번호를 써도 됩니다.",
    ),
    ("settingsNative.peers.showLink", "Show link", "링크 표시"),
    (
        "settingsNative.peers.addTitle",
        "Connect a daemon",
        "데몬 연결",
    ),
    (
        "settingsNative.peers.editTitle",
        "Edit connected daemon",
        "연결된 데몬 편집",
    ),
    (
        "settingsNative.peers.sheetIntro",
        "Enter how {{name}} reaches the other daemon. On that computer, copy the pairing link from Settings → Daemon server → Pairing and relay (in a terminal: paseo daemon pair), or use its direct address and password.",
        "{{name}}에서 상대 데몬에 접속할 정보를 입력하세요. 상대 컴퓨터의 Passession에서 설정 → 데몬 서버 → 페어링 및 릴레이의 링크를 복사하거나(터미널에서는 paseo daemon pair), 직접 연결 주소와 비밀번호를 사용합니다.",
    ),
    ("settingsNative.peers.name", "Name", "이름"),
    (
        "settingsNative.peers.namePlaceholder",
        "Optional. Shown in this list and to agents.",
        "선택 사항. 이 목록과 에이전트에게 표시됩니다.",
    ),
    (
        "settingsNative.peers.methodLink",
        "Pairing link",
        "페어링 링크",
    ),
    (
        "settingsNative.peers.methodAddress",
        "Address and password",
        "주소와 비밀번호",
    ),
    ("settingsNative.peers.link", "Pairing link", "페어링 링크"),
    (
        "settingsNative.peers.linkHint",
        "Treat the link like a password: anyone who has it can connect to that daemon.",
        "링크는 비밀번호처럼 다루세요. 링크를 가진 사람은 그 데몬에 접속할 수 있습니다.",
    ),
    (
        "settingsNative.peers.linkRequired",
        "Paste the other daemon's pairing link.",
        "상대 데몬의 페어링 링크를 붙여 넣으세요.",
    ),
    ("settingsNative.peers.address", "Address", "주소"),
    (
        "settingsNative.peers.addressPlaceholder",
        "192.168.0.10 or host.example.com",
        "192.168.0.10 또는 host.example.com",
    ),
    (
        "settingsNative.peers.addressRequired",
        "Enter the other daemon's IP address or host name.",
        "상대 데몬의 IP 주소나 호스트 이름을 입력하세요.",
    ),
    (
        "settingsNative.peers.addressInvalid",
        "Enter an IP address or host name, for example 192.168.0.10.",
        "IP 주소나 호스트 이름을 입력하세요. 예: 192.168.0.10",
    ),
    ("settingsNative.peers.port", "Port", "포트"),
    (
        "settingsNative.peers.portInvalid",
        "Enter a port from 1 to 65535.",
        "1에서 65535 사이의 포트를 입력하세요.",
    ),
    (
        "settingsNative.peers.portConflict",
        "This differs from the port in the address. Enter the port in one place.",
        "주소에 적은 포트와 다릅니다. 포트는 한 곳에만 입력하세요.",
    ),
    ("settingsNative.peers.password", "Password", "비밀번호"),
    (
        "settingsNative.peers.passwordHint",
        "Only if the other daemon has a password.",
        "상대 데몬에 비밀번호가 설정된 경우에만 입력하세요.",
    ),
    (
        "settingsNative.peers.tls",
        "Connect with TLS",
        "TLS로 연결",
    ),
    (
        "settingsNative.peers.tlsHint",
        "Only when a TLS proxy sits in front of the other daemon.",
        "상대 데몬 앞에 TLS 프록시가 있을 때만 켜세요.",
    ),
    (
        "settingsNative.peers.currentTarget",
        "Connects to {{target}}",
        "{{target}}에 연결합니다",
    ),
    (
        "settingsNative.peers.changeConnection",
        "Change details",
        "연결 정보 변경",
    ),
    (
        "settingsNative.peers.keepConnection",
        "Keep current details",
        "기존 정보 유지",
    ),
    (
        "settingsNative.peers.enabled",
        "Use this connection",
        "이 연결 사용",
    ),
    (
        "settingsNative.peers.enabledHint",
        "When off, the details are kept and agents cannot reach this daemon.",
        "끄면 연결 정보는 남고 에이전트가 이 데몬에 접근할 수 없습니다.",
    ),
    ("settingsNative.peers.advanced", "Advanced", "고급"),
    (
        "settingsNative.peers.metadata",
        "Metadata",
        "메타데이터",
    ),
    (
        "settingsNative.peers.metadataHint",
        "One key=value per line, for example role=build. Agents see it when they choose a daemon.",
        "한 줄에 key=value 하나씩 입력합니다(예: role=build). 에이전트가 데몬을 고를 때 볼 수 있습니다.",
    ),
    (
        "settingsNative.peers.acceptIdentity",
        "Accept a new daemon identity",
        "새 데몬 ID 허용",
    ),
    (
        "settingsNative.peers.acceptIdentityHint",
        "Turn on only when the other daemon was reinstalled and its ID changed.",
        "상대 데몬을 다시 설치해 ID가 바뀐 경우에만 켜세요.",
    ),
    ("settingsNative.peers.connect", "Connect", "연결"),
    (
        "settingsNative.peers.invalidConnection",
        "These details could not be read. Paste the whole pairing link, or check the address and port.",
        "연결 정보를 읽을 수 없습니다. 페어링 링크 전체를 붙여 넣었는지, 주소와 포트가 맞는지 확인하세요.",
    ),
    (
        "settingsNative.peers.duplicate",
        "This daemon is already in the list. Edit that entry instead.",
        "이미 목록에 있는 데몬입니다. 그 항목을 편집하세요.",
    ),
    (
        "settingsNative.toolUpdate.title",
        "Agent tools",
        "에이전트 도구",
    ),
    (
        "settingsNative.toolUpdate.about",
        "Updates agent tools installed on this host with each tool's own update command. Running sessions are not restarted.",
        "이 호스트에 설치된 에이전트 도구를 각 도구의 업데이트 명령으로 업데이트합니다. 실행 중인 세션은 다시 시작하지 않습니다.",
    ),
    (
        "settingsNative.toolUpdate.rowTitle",
        "Tool version",
        "도구 버전",
    ),
    (
        "settingsNative.toolUpdate.checkAll",
        "Check all again",
        "모두 다시 확인",
    ),
    (
        "settingsNative.toolUpdate.notChecked",
        "Not checked yet",
        "아직 확인하지 않았습니다",
    ),
    (
        "settingsNative.toolUpdate.installed",
        "Installed: {{version}}",
        "설치된 버전: {{version}}",
    ),
    (
        "settingsNative.toolUpdate.checking",
        "Checking for a new version…",
        "새 버전을 확인하는 중…",
    ),
    (
        "settingsNative.toolUpdate.current",
        "{{version}} · Up to date",
        "{{version}} · 최신 버전입니다",
    ),
    (
        "settingsNative.toolUpdate.currentUnknown",
        "Up to date",
        "최신 버전입니다",
    ),
    (
        "settingsNative.toolUpdate.available",
        "{{installed}} → {{latest}} available",
        "{{installed}} → {{latest}} 업데이트 가능",
    ),
    (
        "settingsNative.toolUpdate.availableUnknown",
        "{{latest}} available",
        "{{latest}} 업데이트 가능",
    ),
    (
        "settingsNative.toolUpdate.updating",
        "Updating…",
        "업데이트하는 중…",
    ),
    (
        "settingsNative.toolUpdate.updated",
        "Updated to {{version}}",
        "{{version}} 버전으로 업데이트했습니다",
    ),
    (
        "settingsNative.toolUpdate.updatedUnknown",
        "Updated",
        "업데이트했습니다",
    ),
    (
        "settingsNative.toolUpdate.sessionsKeepOld",
        "{{count}} running sessions use the new version after they restart.",
        "실행 중인 세션 {{count}}개는 다시 시작해야 새 버전을 사용합니다.",
    ),
    (
        "settingsNative.toolUpdate.external",
        "Another installer manages this tool. Update it there.",
        "다른 설치 관리자가 관리하는 도구입니다. 그 관리자에서 업데이트하세요.",
    ),
    (
        "settingsNative.toolUpdate.failed",
        "The check or the update did not finish.",
        "확인 또는 업데이트를 끝내지 못했습니다.",
    ),
    (
        "settingsNative.toolUpdate.check",
        "Check for updates",
        "업데이트 확인",
    ),
    (
        "settingsNative.toolUpdate.recheck",
        "Check again",
        "다시 확인",
    ),
    ("settingsNative.toolUpdate.update", "Update", "업데이트"),
    (
        "settingsNative.toolUpdate.showLog",
        "Show log",
        "기록 보기",
    ),
    (
        "settingsNative.toolUpdate.logTitle",
        "{{name}} update log",
        "{{name}} 업데이트 기록",
    ),
    (
        "settingsNative.toolUpdate.confirmTitle",
        "Update {{name}}",
        "{{name}} 업데이트",
    ),
    (
        "settingsNative.toolUpdate.confirmSessions",
        "{{count}} running {{name}} sessions keep using the installed version until they restart. New sessions use the new version.",
        "실행 중인 {{name}} 세션 {{count}}개는 다시 시작하기 전까지 지금 버전으로 계속 실행됩니다. 새 세션은 새 버전을 사용합니다.",
    ),
    (
        "settingsNative.toolUpdate.noPermission",
        "This connection may not update tools on this host (needs daemon.manage).",
        "이 연결로는 이 호스트의 도구를 업데이트할 수 없습니다(daemon.manage 권한 필요).",
    ),
    (
        "settingsNative.toolUpdate.unsupported",
        "Passession cannot update this installation. Update the tool the way it was installed.",
        "이 설치는 Passession에서 업데이트할 수 없습니다. 도구를 설치한 방법으로 직접 업데이트하세요.",
    ),
    (
        "settingsNative.toolUpdate.busy",
        "Another job is using this tool's program. Try again shortly.",
        "같은 실행 파일을 쓰는 다른 작업이 진행 중입니다. 잠시 후 다시 시도하세요.",
    ),
    ("settingsNative.hubAccess", "Hub", "허브"),
    (
        "settingsNative.hubAbout",
        "A hub is a separate service for workflows started from outside. Daemon connections do not need one.",
        "허브는 외부에서 시작되는 워크플로를 위한 별도 서비스입니다. 데몬 간 연결에는 필요하지 않습니다.",
    ),
    (
        "settingsNative.relationship",
        "Hub connection",
        "허브 연결 상태",
    ),
    (
        "settingsNative.hubStateNotConnected",
        "Not connected",
        "연결되지 않음",
    ),
    ("settingsNative.hubStatePending", "Pending", "대기 중"),
    ("settingsNative.hubStateConnecting", "Connecting", "연결 중"),
    ("settingsNative.hubStateConnected", "Connected", "연결됨"),
    (
        "settingsNative.hubStateReconnecting",
        "Reconnecting",
        "다시 연결 중",
    ),
    (
        "settingsNative.hubStateDisconnecting",
        "Disconnecting",
        "연결 해제 중",
    ),
    ("settingsNative.hubStateActive", "Active", "활성"),
    ("settingsNative.hubStateRevoked", "Revoked", "해지됨"),
    ("settingsNative.connectHub", "Connect hub", "허브 연결"),
    ("settingsNative.hubUrl", "Hub URL", "허브 URL"),
    (
        "settingsNative.registrationToken",
        "Registration token",
        "등록 토큰",
    ),
    ("settingsNative.disconnect", "Disconnect", "연결 해제"),
    (
        "settingsNative.disconnectHubTitle",
        "Disconnect hub?",
        "허브 연결을 해제할까요?",
    ),
    (
        "settingsNative.disconnectHubMessage",
        "Revoke this hub relationship?",
        "이 허브 관계를 취소할까요?",
    ),
    (
        "settingsNative.updateDiagnostics",
        "Update diagnostics",
        "업데이트 진단",
    ),
    (
        "settingsNative.identityChanged",
        "Daemon identity changed",
        "데몬 ID가 변경되었습니다",
    ),
    (
        "settingsNative.replacementUnconfirmed",
        "Replacement worker could not be confirmed. Check daemon status and logs.",
        "교체 워커를 확인하지 못했습니다. 데몬 상태와 로그를 확인하세요.",
    ),
    (
        "settingsNative.restartAcknowledged",
        "Restart acknowledged: {{acknowledged}}. {{error}}",
        "재시작 확인됨: {{acknowledged}}. {{error}}",
    ),
    (
        "settingsNative.packageFailed",
        "Package installation failed",
        "패키지 설치에 실패했습니다",
    ),
    (
        "settingsNative.versionMismatch",
        "Expected installed version {{expected}}; observed worker {{observed}}.",
        "설치된 버전 {{expected}}을(를) 예상했지만 워커는 {{observed}}입니다.",
    ),
    (
        "settingsNative.packageUnconfirmed",
        "Package installed; replacement worker version was not confirmed. {{error}}",
        "패키지는 설치되었지만 교체 워커 버전을 확인하지 못했습니다. {{error}}",
    ),
    ("settingsNative.unknownVersion", "unknown", "알 수 없음"),
    (
        "settingsNative.otherOperation",
        "Daemon answered for a different update operation.",
        "데몬이 다른 업데이트 작업에 대해 응답했습니다.",
    ),
    (
        "settingsNative.desktopUnavailable",
        "The native desktop host service has not initialized.",
        "네이티브 데스크톱 호스트 서비스가 초기화되지 않았습니다.",
    ),
    (
        "settingsNative.hopliteUpdate",
        "Update the host to add Hoplite.",
        "Hoplite를 추가하려면 호스트를 업데이트하세요.",
    ),
    (
        "settingsNative.profileRemoved",
        "This profile was removed on the host while the editor was open. Close the editor and create a new profile instead.",
        "편집기가 열려 있는 동안 호스트에서 이 프로필이 제거되었습니다. 편집기를 닫고 새 프로필을 만드세요.",
    ),
    (
        "settingsNative.usageNotReady",
        "Host connection is not ready",
        "호스트 연결이 준비되지 않았습니다",
    ),
    (
        "settingsNative.usageUpdateHost",
        "Update the host to see usage.",
        "사용량을 보려면 호스트를 업데이트하세요.",
    ),
    (
        "settingsNative.usageIncomplete",
        "Some usage sources or sessions are unavailable. Received reports remain visible.",
        "일부 사용량 소스나 세션을 사용할 수 없습니다. 받은 보고서는 계속 표시됩니다.",
    ),
    (
        "settingsNative.invalidEndpoint",
        "Invalid endpoint — edit this connection",
        "잘못된 엔드포인트 — 이 연결을 편집하세요",
    ),
    (
        "settingsNative.maintenance",
        "Daemon update in progress",
        "데몬 업데이트 진행 중",
    ),
    ("settingsNative.statusOnline", "Online", "온라인"),
    ("settingsNative.statusConnecting", "Connecting", "연결 중"),
    ("settingsNative.statusError", "Error", "오류"),
    ("settingsNative.statusOffline", "Offline", "오프라인"),
    (
        "settingsNative.githubRateLimited",
        "GitHub is limiting update checks from this network. Try again after {{time}}.",
        "GitHub이 이 네트워크의 업데이트 확인 요청을 제한하고 있어요. {{time}} 이후 다시 시도하세요.",
    ),
];
