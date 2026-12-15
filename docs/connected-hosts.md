# Connected hosts

A connected host is a daemon-to-daemon registration owned by the daemon that stores it. To let
agents on A delegate to B, register B on A with `psess --host A host add`, `psess.hosts`, or in the
app under **Settings → host A → Connected daemons**.
Management uses the stable `registrationId` created before B is reachable; delegation uses
B's learned `serverId`.

A direct host saved in the app lets that client connect to a daemon; it does not enroll a peer
for the daemon that runs the agent. [Hub](hub.md) is a separate service for externally triggered
workflows, with its own enrollment and grants. Neither an app connection nor Hub enrollment is
required for a daemon peer or substitutes for registering one.

## Ownership and authority

Credentials live in A's `hosts.json`, written atomically with mode `0600` on POSIX systems. Discovery returns a safe
target description. Replacement inputs never come back through a read API. Keep this file private
when collecting diagnostics or backing up daemon state.

The authenticated producer owns its source key. Repeating an unchanged add returns the saved entry,
including a user's disabled state. Changed input requires an explicit update. Display labels and
access can be changed by users with `tunnel.manage`; connection and metadata changes require the
producer or `access.manage`. Removing a producer-managed entry allows that producer to add it again.
Disabling retains the opt-out.

Each enabled registration owns one physical daemon link, shared by status monitoring and every
routed API scope. Each scope owns an isolated virtual session on B. A derives its identity from the
admitted origin session, producer, and logical SDK scope. B admits virtual sessions under the actual
physical link principal, then intersects forwarded caller grants with that link's current authority.
Changing or resuming a parent's grants closes its existing channels; reconnect re-admits demand with
current authority. A routed API cannot select a second hop, and saving a host grants no reverse access.

A producer that registers a host through a routed API is qualified on B as
`route:<B principal>:<A serverId>:<A producer>`, with each component percent-encoded. This namespace belongs to the authenticated link
principal. An ordinary direct B consumer does not become that producer by supplying a source key.
The optional `server_info.sourceId` reports this producer identity separately from the authenticated admission principal.
Trusted server plugins retain the authority of their runtime; they are not sandboxed by this feature.

## Delegating agents

For work on the calling daemon, use the current provider's native subagent tools, if available.
The injected MCP catalog and native tool manifest do not offer local PSESS agent creation,
prompting, listing, or observation through these delegation tools. Human/unbound MCP clients
retain `list_hosts`, `create_agent`, `send_agent_prompt`, `get_agent_status`, `get_agent_activity`,
and `list_agents`. The five session tools still accept an optional `serverId`; omission selects
the calling daemon.

For work on another daemon, use the agent-bound catalog:

1. Call `list_connected_daemons` and take the destination's `serverId` from `hosts`, not `self`,
   a display label, or a `registrationId`. Remote session operations and model discovery require
   this non-local ID; there is no local fallback.
2. To continue an existing conversation, use `list_remote_agents` (optionally with a destination
   `cwd`) or a known destination `agentId`. Confirm the intended session with
   `get_remote_agent_status` or `get_remote_agent_activity`, then use `send_remote_agent_prompt`
   with `{serverId, agentId, prompt}`. Reusing a session does not change its parentage.
3. To start a fresh child, call `list_remote_models` with that `serverId` and optionally search by
   `query`. Copy the chosen row's `providerModel` into `create_remote_agent.provider`. Pass the
   same `serverId`, an existing destination `cwd`, `title`, and `initialPrompt`. Save the returned
   `{serverId, agentId}` for follow-ups. Remote lists do not default to the caller's directory;
   local directory and provider settings are not inherited by a new child. Local provider, model,
   and profile discovery tools are available to owner MCP clients, not to bound agents.

Tool injection is off by default. Enabling it (and permitting the tool in the provider policy)
exposes the interface; it does not grant destination access. Each operation still goes through
the destination's normal RPC permission checks under the peer link's actual authority. The
destination provider's mode and permission prompts are independent of those daemon grants.
Remote creation and prompting return without waiting for work to finish. `notifyOnFinish`
defaults to `true`; leave it on and await the notification rather than polling.

Routed tool results include the destination `serverId`; destination failures surface as tool
errors with `{serverId, error}` rather than protocol errors.

The parent’s Subagents track shows qualified children across connected hosts. Opening a child uses
the ordinary conversation on the destination's session. The runtime selects among that host's
connection candidates, including direct connections and routes discovered through another daemon.
Adding a direct connection to a discovered host adds another candidate. If no candidate connects,
the destination workspace keeps its existing disconnected or reconnecting behavior.

Finish notifications name the destination server and child agent. The caller's daemon owns durable
subscription intent and restores observation through the same routed wait and permission observation
used during ordinary operation. Restarting the caller's daemon does not imply that a remote child
stopped. Three failed remote observation attempts end the subscription with a notification that the
child could not be observed and its status is unknown. This does not prove the host is offline: remote
RPC failures also prevent observation. Attempts use capped backoff; a connection still
in progress does not spend that budget. A confirmed removed registration reports host unavailability
immediately through the same path. Neither notice claims the child finished. Intent remains stored
until the parent accepts dispatch, then is consumed; reconnecting does not restore that watch. The
parent decides whether to inspect the child or delegate again.

A definitely unsent prompt returns a tool error and creates no notification. An ambiguous prompt
response retains intent because the destination may have admitted it; observation then follows the
same retry policy. A confirmed missing child reports unavailability.

Remote creation and local subscription persistence are separate commits. A failed local write reports
failure even if the destination already created the child; inspect it before retrying creation.
See [finish notification lifetime](agent-lifecycle.md#relationships) for registration, acknowledgment,
and duplicate-delivery semantics. Concurrent prompts gain no turn attribution.

## Running commands on a connected daemon

Use `run_remote_command` for a bounded shell job, [file transfers](../public-docs/mcp.md#transfer-files-with-a-connected-daemon),
or both. Send files with `uploads` (`workspace.write`) and retrieve them with `downloads`
(`workspace.read`). For a persistent PTY use the terminal tools instead.
Include the peer's `serverId` with every request; terminal IDs identify a resource only on that
daemon. If the connection is unavailable or lost, never fall back to local execution.

Listing terminals and capturing output use ordinary workspace read authority. With
`workspace.write` on the daemon link, terminal creation, input, termination, and one-shot
commands run on the destination without waiting for confirmation there. Never replay a
mutation after a lost response. See the [MCP reference](../public-docs/mcp.md#terminals).

## Connections and recovery

The Rust connector in `packages/client` owns daemon target parsing and each connection attempt, including a fresh
SSH process, and is shared by the daemon and Rust SDK. SSH reaches an already running daemon. The client connection lifecycle owns
physical reconnect and keepalive; the registry retains configuration, identity acceptance, and recovery
status. Unreachable registrations remain saved. Identity is pinned when discovered. The discovery
directory exposes the calling daemon's OS as `self.os` and the reported peer OS as `hosts[].os`
(e.g. `linux`, `macos`, `windows`). An offline entry shows the last verified connection's OS
observation, or `null` when unavailable. Do not infer peer OS from the origin or the connection
transport. Use the destination OS for shell syntax and filesystem paths. Self and duplicate
registrations remain inspectable; a changed destination requires explicit identity replacement.

Both daemons advertise `connectedHosts`; the shared link additionally requires `hostMultiplexing`.
A completes capability and pinned-identity checks on each physical recovery before admitting channels. There is no local fallback. An older daemon continues to serve existing local
operations; requesting this feature gives update guidance.

Disposing a routed API releases its observations and session. It does not remove the saved host or
affect sibling API scopes. Disposing the origin cascades to its derived scopes. Observations restore
through the usual owned-subscription contract. The ordinary client queues new requests while connecting
within its existing deadline and rejects requests while disconnected. Connection loss clears old
waiters and queued sends. Submitted requests with no response fail with `DaemonConnectionError`
(`DAEMON_CONNECTION_LOST`), optional `outcome: "unknown"` and known `serverId`. Inspect the destination
before retrying a mutation.
Ordinary non-recoverable mutations are not automatically replayed. Existing acknowledged/idempotent
creation recovery retains its request identity and resumes through the ordinary creation lifecycle. Multiplexing changes only the transport: ordinary permission
RPC codes pass through unchanged, and connection/recovery behavior matches direct clients.

Text session envelopes carry a channel identifier. Binary routing adds an opcode, a bounded UTF-8
channel identifier, and the original terminal or file-transfer bytes. It never converts those bytes to
base64 JSON. The existing direct binary opcodes and 100 MiB message limit remain unchanged; routed
payloads reserve space for the routing header inside that limit. Relay encryption retains its own
existing frame limit.

Host links cap saved registrations, simultaneous channels, handshake lifetime, frames, physical
output, and aggregate queued bytes. Capacity checks use the actual escaped outer JSON or binary
frame size. Awaitable output completes when the physical send completes. An overflowing channel
closes without closing siblings or the saved link. Routed sessions release resources on disconnect;
subscription demand is rebuilt by its owning client on reconnect.

See the [SDK reference](../public-docs/sdk/reference.md#providers-configuration-and-connected-hosts),
[CLI reference](../public-docs/cli.md#connected-hosts), and
[plugin reference](../public-docs/plugins/reference.md#connected-hosts).
