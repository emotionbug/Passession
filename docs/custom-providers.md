# Custom Provider Configuration

PSESS supports configuring custom agent providers through `config.json` (located at `$PSESS_HOME/config.json`, typically `~/.psess/config.json`). You can extend built-in providers with different API backends, add ACP-compatible agents, set custom binaries, disable providers, and create multiple profiles for the same underlying provider.

Provider definitions live under `agents.providers` in config.json:

```json
{
  "version": 1,
  "agents": {
    "providers": {
      "provider-id": { ... }
    }
  }
}
```

Provider IDs must be lowercase alphanumeric with hyphens (`/^[a-z][a-z0-9-]*$/`).

Each provider catalog refresh waits up to 2 minutes. If a provider loads many plugins or a large
agent catalog during startup, raise the limit in milliseconds:

```json
{
  "agents": {
    "catalogRefreshTimeoutMs": 180000
  }
}
```

The limit applies independently to every provider refresh and covers availability plus the entire
catalog probe. `PSESS_PROVIDER_REFRESH_TIMEOUT_MS` sets it when the config field is absent.

### Updating provider tools

Daemon owners can check for a newer version of OMP and select **Update** under
**Settings → your host → Version → Agent tools**, or in the provider's sheet under
**Settings → your host → Providers**. Passession runs OMP's own updater on the daemon host.
Existing sessions are not restarted; new sessions use the updated tool. If OMP
reports that another manager owns the install, update it through that manager instead.

An OMP profile that inherits its launch command can update the same tool as its base.
A profile with its own `command` must set `"options": { "toolUpdate": "self" }` to
opt in. The chosen installation must also resolve as `omp` for OMP's own updater.
Set `"options": { "toolUpdate": "off" }` to hide updates for a provider or pinned install.

### OMP model discovery

OMP providers discover models automatically by default. To defer discovery until someone
explicitly refreshes the provider, set `"options": { "catalogDiscovery": "manual" }` on
the OMP provider or a profile that extends it. Passession still checks whether the OMP
executable is available and shows any configured models, but it does not start OMP to
discover models in the background. A provider may be available and have no models.
This setting does not change what OMP itself does when you launch a session.

Models registered by an extension in a running OMP session still update that workspace's
catalog. To refresh an extension that keeps its own discovery cache, set
`options.catalogRefreshCommand` to a fixed argument array beginning with an absolute
executable path (an `.exe` on Windows). Only an authenticated daemon owner can run this
command by explicitly refreshing the provider. Passession runs it directly, with OMP's
configured environment and working directory, and expects a JSON array on standard output.
A successful empty array means no models are registered; a nonempty array tells
Passession to read the updated catalog from OMP, not from the command's output.
Workspaces without an explicit or live catalog can use a successful global refresh.
An empty global catalog after sign-out replaces previously inherited models.
A workspace's own refresh or live catalog takes precedence, even when empty.

### Private setup before the first model

An OMP extension that requires sign-in can provide a separate `setupCommand`. This
is an administrator-configured executable, not an agent tool, shell, or slash
command. For example, an installation under `/opt/omp-kiro` can configure:

```json
{
  "extends": "omp",
  "label": "Kiro HTTP",
  "enabled": true,
  "command": ["/usr/local/bin/omp", "--trusted-extension", "/opt/omp-kiro/index.js"],
  "env": { "OMP_KIRO_TRANSPORT": "http", "OMP_KIRO_DISCOVERY": "manual" },
  "options": {
    "catalogDiscovery": "manual",
    "setupCommand": ["/usr/bin/node", "/opt/omp-kiro/setup-device.mjs"],
    "catalogRefreshCommand": ["/usr/bin/node", "/opt/omp-kiro/auth-cli.mjs", "models", "--omp-json"]
  }
}
```

Put the entry under `agents.providers`, point all paths at the trusted installation,
and give the helper and OMP the same credential store and network settings.
In **Settings → Providers**, a directly connected, authenticated owner can open
setup even when the provider has no models. Closing setup cancels the helper.
After signing in, choose **Refresh models**. In standalone OMP use `/kiro-login`;
Passession does not run that command in a shared conversation.

Setup programs write one JSON object per line to stdout. Every step has a unique
`id`, `kind`, and public `label`. An `input` or `select` step receives one
`{"id":"<step id>","value":"<answer>"}` line on stdin; `select` supplies an
`options` array of `{ "value": ..., "label": ... }`. A `verify` step can show an
HTTPS `url` and public user `code` while the helper waits for the identity provider.
Finish with `done` (optionally `refreshNeeded: true`) or `error`. Do not output
tokens, passwords or private device codes. The daemon never opens URLs for the user.

Passession sets `PASSESSION_SETUP_UI_VERSION=2` in the setup helper’s environment.
Only when it equals `2` may the helper use these additional fields:

- `input` can include `masked: false` for explicitly non-secret values such as a
  region. Inputs are otherwise masked, including in older clients.
- `error` may include a fixed `reason` code: `invalid_account`, `invalid_start_url`,
  `invalid_region`, `access_denied`, `expired`, `tls_error`, `network_error`,
  `request_timeout`, `oidc_registration`, `oidc_device`, or `oidc_token`.
- Use `done` with `reason: "no_profiles"`, `"no_models"`, or `"refresh_failed"`
  when sign-in was saved but model discovery was empty or failed. Set
  `refreshNeeded: true` if the catalog couldn’t be updated.

The daemon replaces terminal labels and drops unrecognized reasons. Never put raw
errors, entered values, URLs, or credentials in terminal steps. Clients advertise
`provider_setup_ui_v2` in their hello to receive these optional fields; older
clients get the original step shapes. Helpers must also use the original step
shapes when the environment variable is unset or is not `2`.

## Provider options

Set provider defaults in `agents.providers.<id>.options`. At agent creation, use
`providerOptions` on the wire or `config.options` in the SDK. Both are opaque
`Record<string, unknown>` values: the provider owns validation and application.
Claude, Codex, and OpenCode reject unknown keys with a key-specific creation error.
Providers without option handling ignore the record.

The daemon deep-merges the agent's options over the provider defaults at each
session launch or resume. Plain objects merge recursively; arrays, scalars, and
`null` replace the base value. Only the agent's own options are persisted, so edits
to provider defaults apply on the next launch or resume. A profile inherits its
base provider's options unless it sets its own options record.

```json
{
  "agents": {
    "providers": {
      "codex": {
        "options": { "sandbox_mode": "read-only", "approval_policy": "never" }
      }
    }
  }
}
```

See the [SDK provider options guide](../public-docs/sdk/provider-options.md) for
per-agent examples and provider-specific keys.

---

## Table of Contents

- [Extending a built-in provider](#extending-a-built-in-provider)
- [Z.AI (Zhipu) coding plan](#zai-zhipu-coding-plan)
- [Alibaba Cloud (Qwen) coding plan](#alibaba-cloud-qwen-coding-plan)
- [Codex with a custom OpenAI-compatible endpoint](#codex-with-a-custom-openai-compatible-endpoint)
- [Multiple profiles for the same provider](#multiple-profiles-for-the-same-provider)
- [Custom binary for a provider](#custom-binary-for-a-provider)
- [Disabling a provider](#disabling-a-provider)
- [ACP providers](#acp-providers)
- [Provider override reference](#provider-override-reference)

---

## Extending a built-in provider

Use `extends` to create a new provider entry that inherits from a built-in provider (claude, codex, copilot, opencode, pi, omp). The new provider gets its own entry in the provider list, with its own label, environment, and model definitions.

```json
{
  "agents": {
    "providers": {
      "my-claude": {
        "extends": "claude",
        "label": "My Claude",
        "description": "Claude with custom API endpoint",
        "env": {
          "ANTHROPIC_API_KEY": "sk-ant-...",
          "ANTHROPIC_BASE_URL": "https://my-proxy.example.com/v1"
        }
      }
    }
  }
}
```

Required fields for custom providers:

- `extends` — which built-in provider to inherit from (or `"acp"`)
- `label` — display name in the UI

See [Codex with a custom OpenAI-compatible endpoint](#codex-with-a-custom-openai-compatible-endpoint) below for the dedicated Codex example.

---

## Z.AI (Zhipu) coding plan

[Z.AI](https://z.ai) is a Chinese AI company (Zhipu AI) that offers an Anthropic-compatible API endpoint. Their GLM Coding Plan provides flat-rate access to GLM models through Claude Code's Anthropic API protocol. These are **not** Anthropic Claude models — they are Zhipu's own GLM models exposed through an Anthropic-compatible API.

### Setup

1. Register at [z.ai](https://z.ai) and subscribe to a coding plan
2. Create an API key from the Z.AI dashboard
3. Add a provider entry in config.json:

```json
{
  "agents": {
    "providers": {
      "zai": {
        "extends": "claude",
        "label": "ZAI",
        "env": {
          "ANTHROPIC_AUTH_TOKEN": "<your-zai-api-key>",
          "ANTHROPIC_BASE_URL": "https://api.z.ai/api/anthropic",
          "API_TIMEOUT_MS": "3000000"
        },
        "disallowedTools": ["WebSearch"],
        "models": [
          { "id": "glm-4.5-air", "label": "GLM 4.5 Air" },
          { "id": "glm-5-turbo", "label": "GLM 5 Turbo", "isDefault": true },
          { "id": "glm-5.1", "label": "GLM 5.1" }
        ]
      }
    }
  }
}
```

### Available models

| Model         | Tier                |
| ------------- | ------------------- |
| `glm-5.1`     | Advanced (flagship) |
| `glm-5-turbo` | Advanced            |
| `glm-4.7`     | Standard            |
| `glm-4.5-air` | Lightweight         |

### Notes

- `ANTHROPIC_AUTH_TOKEN` is used instead of `ANTHROPIC_API_KEY` — this is the z.ai API key
- The `API_TIMEOUT_MS` env var extends the request timeout (z.ai can be slower than direct Anthropic)
- If you get auth errors, run `/logout` inside Claude Code before switching to the z.ai provider
- Web search (`WebSearch` tool) is an Anthropic-only server-side feature — third-party endpoints don't support it. Add `"disallowedTools": ["WebSearch"]` to avoid errors.
- Automated setup is also available: `npx @z_ai/coding-helper`
- Official docs: [docs.z.ai/devpack/tool/claude](https://docs.z.ai/devpack/tool/claude)

---

## Alibaba Cloud (Qwen) coding plan

[Alibaba Cloud Model Studio](https://www.alibabacloud.com/en/campaign/ai-scene-coding) offers a coding plan that routes Claude Code requests to Qwen models through an Anthropic-compatible API. Like z.ai, these are **not** Anthropic Claude models.

### Setup

1. Go to the [Coding Plan page](https://modelstudio.console.alibabacloud.com/ap-southeast-1/?tab=globalset#/efm/coding_plan) on Alibaba Cloud Model Studio (Singapore region)
2. Subscribe to the Pro plan ($50/month)
3. Obtain your plan-specific API key (format: `sk-sp-xxxxx`) — this is different from a standard Model Studio key
4. Add a provider entry in config.json:

```json
{
  "agents": {
    "providers": {
      "qwen": {
        "extends": "claude",
        "label": "Qwen (Alibaba)",
        "env": {
          "ANTHROPIC_AUTH_TOKEN": "sk-sp-<your-coding-plan-key>",
          "ANTHROPIC_BASE_URL": "https://coding-intl.dashscope.aliyuncs.com/apps/anthropic"
        },
        "disallowedTools": ["WebSearch"],
        "models": [
          { "id": "qwen3.5-plus", "label": "Qwen 3.5 Plus", "isDefault": true },
          { "id": "qwen3-coder-next", "label": "Qwen 3 Coder Next" },
          { "id": "kimi-k2.5", "label": "Kimi K2.5" }
        ]
      }
    }
  }
}
```

### API endpoints

| Mode                            | Base URL                                                    |
| ------------------------------- | ----------------------------------------------------------- |
| Coding plan (subscription)      | `https://coding-intl.dashscope.aliyuncs.com/apps/anthropic` |
| Pay-as-you-go (no subscription) | `https://dashscope-intl.aliyuncs.com/apps/anthropic`        |

For pay-as-you-go, use `ANTHROPIC_API_KEY` with a standard Model Studio key (`sk-xxxxx`) instead of `ANTHROPIC_AUTH_TOKEN`.

### Available models

**Recommended for coding plan:**

| Model              | Notes                       |
| ------------------ | --------------------------- |
| `qwen3.5-plus`     | Vision capable, recommended |
| `qwen3-coder-next` | Optimized for coding        |
| `kimi-k2.5`        | Vision capable              |
| `glm-5`            | Zhipu GLM                   |
| `MiniMax-M3`       | MiniMax                     |

**Additional models (pay-as-you-go):**
`qwen3-max`, `qwen3.5-flash`, `qwen3-coder-plus`, `qwen3-coder-flash`, `qwen3-vl-plus`, `qwen3-vl-flash`

### Notes

- API keys must be created in the **Singapore region**
- The coding plan is for personal use only in interactive coding tools
- Web search (`WebSearch` tool) is an Anthropic-only server-side feature — third-party endpoints don't support it. Add `"disallowedTools": ["WebSearch"]` to avoid errors.
- Official docs: [alibabacloud.com/help/en/model-studio/claude-code-coding-plan](https://www.alibabacloud.com/help/en/model-studio/claude-code-coding-plan)

---

## Codex with a custom OpenAI-compatible endpoint

Codex talks to OpenAI's Responses API by default. Custom providers that extend `"codex"` can point Codex at any OpenAI-compatible endpoint (OpenRouter, LiteLLM, vLLM, llama.cpp server, an internal gateway, etc.) by setting `OPENAI_BASE_URL` and `OPENAI_API_KEY` in the provider `env`.

PSESS passes those variables through to the Codex app-server process **and** maps them into Codex's thread config under `model_provider` / `model_providers`, because Codex reads provider routing from config rather than from `OPENAI_BASE_URL` alone.

### Setup

```json
{
  "agents": {
    "providers": {
      "my-codex": {
        "extends": "codex",
        "label": "My Codex",
        "description": "Codex via custom OpenAI-compatible endpoint",
        "env": {
          "OPENAI_API_KEY": "sk-...",
          "OPENAI_BASE_URL": "https://custom-relay.example.com"
        },
        "models": [{ "id": "custom-model", "label": "Custom Model", "isDefault": true }]
      }
    }
  }
}
```

### What PSESS wires up

Under the hood, for each custom Codex provider PSESS injects this into Codex's config:

```toml
model_provider = "my-codex"

[model_providers.my-codex]
name = "My Codex"
base_url = "https://custom-relay.example.com/v1"
wire_api = "responses"
env_key = "OPENAI_API_KEY"
requires_openai_auth = false
```

- `base_url` — taken from `OPENAI_BASE_URL`. If it does not already end in `/v1`, PSESS appends `/v1`. Trailing slashes are stripped.
- `wire_api` — always `"responses"` (OpenAI Responses API protocol).
- `env_key` — set to `"OPENAI_API_KEY"` when that env var is present and non-empty, so Codex reads the key from the same env var PSESS passes through.
- `requires_openai_auth` — forced to `false` when `OPENAI_API_KEY` is provided, so Codex skips its built-in OpenAI login flow.

### Notes

- The endpoint must speak the OpenAI **Responses API**, not just chat completions. Many gateways (OpenRouter, LiteLLM) support both — pick the Responses-compatible route.
- Set `models` explicitly. Custom endpoints expose their own model IDs (`anthropic/claude-opus-4-7`, `qwen/qwen3-coder`, `local/llama`, etc.), and PSESS does not discover them automatically for Codex.
- To run multiple endpoints side-by-side, define multiple entries that each extend `"codex"` with different IDs, labels, and env. Each appears as its own provider in the app.
- If you only want to override the binary (e.g. a nightly Codex build) without changing the endpoint, omit `OPENAI_BASE_URL` and use `command` instead — see [Custom binary for a provider](#custom-binary-for-a-provider).

---

## Multiple profiles for the same provider

You can create multiple entries that extend the same built-in provider. Each gets its own entry in the provider list with independent credentials, models, and environment.

"Profile" here means a provider alias, and it is not an **Agent profile** — that is a named bundle of provider, model, mode, thinking option and features, stored under `daemon.agentProfiles`. See [glossary.md](glossary.md) for all four senses of the word.

Example: two different Anthropic accounts as separate profiles:

```json
{
  "agents": {
    "providers": {
      "claude-work": {
        "extends": "claude",
        "label": "Claude (Work)",
        "description": "Work Anthropic account",
        "env": {
          "ANTHROPIC_API_KEY": "sk-ant-work-..."
        }
      },
      "claude-personal": {
        "extends": "claude",
        "label": "Claude (Personal)",
        "description": "Personal Anthropic account",
        "env": {
          "ANTHROPIC_API_KEY": "sk-ant-personal-..."
        }
      }
    }
  }
}
```

Each profile appears as a separate provider in the PSESS app. You can select which one to use when launching an agent.

You can also combine profiles with model overrides to pin specific models per profile:

```json
{
  "agents": {
    "providers": {
      "claude-fast": {
        "extends": "claude",
        "label": "Claude (Fast)",
        "models": [{ "id": "claude-sonnet-4-6", "label": "Sonnet 4.6", "isDefault": true }]
      },
      "claude-smart": {
        "extends": "claude",
        "label": "Claude (Smart)",
        "models": [{ "id": "claude-opus-4-6", "label": "Opus 4.6", "isDefault": true }]
      }
    }
  }
}
```

---

## Custom binary for a provider

Override the command used to launch any provider with the `command` field. This is an array where the first element is the binary and the rest are arguments.

### Override a built-in provider's binary

```json
{
  "agents": {
    "providers": {
      "claude": {
        "command": ["/opt/claude-nightly/claude"]
      }
    }
  }
}
```

### Use a custom wrapper script

```json
{
  "agents": {
    "providers": {
      "claude": {
        "command": ["/usr/local/bin/my-claude-wrapper", "--verbose"]
      }
    }
  }
}
```

### Custom binary on a derived provider

```json
{
  "agents": {
    "providers": {
      "my-codex": {
        "extends": "codex",
        "label": "Codex (Custom Build)",
        "command": ["/home/user/codex-dev/target/release/codex"]
      }
    }
  }
}
```

The `command` array completely replaces the default command for that provider. The binary must exist on the system — PSESS checks for its availability and will mark the provider as unavailable if not found.

### OMP profiles and Pi-compatible forks

Passession supports OMP 19.5.0 and later. The built-in `omp` provider is disabled by default; enable it with:

```json
{
  "agents": {
    "providers": {
      "omp": { "enabled": true }
    }
  }
}
```

Custom OMP profiles should extend `omp`. They inherit the OMP adapter's `rpc-ui` approvals, native PSESS host tools, provider-managed subagents, and import behavior:

```json
{
  "agents": {
    "providers": {
      "omp-work": {
        "extends": "omp",
        "label": "Oh My Pi (Work)",
        "command": ["omp", "--profile", "work"],
        "options": {
          "rpcTimeoutMs": 60000,
          "smolModel": "openai/gpt-5-mini",
          "slowModel": "anthropic/claude-opus-4-1",
          "planModel": "openai/o3"
        }
      }
    }
  }
}
```

`options.sessionDir` overrides where Passession looks for saved OMP JSONL files
to import. It does not tell OMP where to write new sessions. Without the
override, Passession follows the configured OMP `--session-dir` and
`--profile` flags, including named profiles already migrated to
`XDG_DATA_HOME/omp/profiles/<name>/sessions`. For a wrapper that chooses a
directory itself, set `options.sessionDir` explicitly. A configured `--session-id`
applies to the initial launch, not to catalog probes or ordinary reopenings.

Passession reopens saved conversations from the original file. OMP can defer
writing that file until the first exchange. If the host can verify that the
session was never used, it can reopen the empty session with its original ID
and directory. It does not create an empty replacement for a conversation
with recorded activity. If the journal is missing, keep the saved messages,
restore the original file on the host, then retry or reconnect.

Change approval mode when the session is idle. Passession reopens the same
saved conversation in the new mode. If OMP rejects the change, Passession
tries to reopen it in the previous mode. An unsaved conversation with messages
cannot change modes without losing its history.

With OMP 19.7.1 or later, tool approvals appear below the call they control.
For a tool invoked inside Eval or Bash, look below the enclosing call. If
that call isn't visible in the loaded conversation, the approval appears at
the end as before. When the cards are off screen, **Approval pending** takes
you to the first one. `psess inspect <agent> --json` lists the call's
`toolCallId` and, for nested tools, its `parentToolCallId` under
`PendingPermissions`. Use the request's `id` to answer it.

If the last model or its provider has been removed from OMP, Passession keeps
the saved conversation and reports that it needs a model. Open that session's
model picker and select an available replacement to continue the same history.
Passession does not pick another provider or send a prompt on your behalf.

Passession waits up to 20 seconds for a new OMP session to start, or 120 seconds
when reopening or forking a saved session so OMP can load a long transcript.
Steering allows 130 seconds for providers that wait for the current request
to settle. Other control requests have a 60-second deadline.
`options.rpcTimeoutMs` overrides these defaults.
Passession negotiates lossless RPC v2 when OMP advertises it.

OMP can send [`ask` decks](https://github.com/can1357/oh-my-pi/blob/v19.5.0/docs/tools/ask.md)
as well as HTML forms. Passession shows the deck's text and two choices per
question. Any unanswered question is skipped; dismissing the dialog cancels
the whole deck. Imported conversations show OMP's option notes, including
comments on choices you didn't select. OMP 19.7 supports writing those notes
in its own UI, not through its RPC form dialog.
For text and editor questions, **Submit** preserves whitespace and can send
an empty response when allowed. **Dismiss** cancels the request. A rejected
answer leaves the question open for another attempt. Enter secrets only in
standalone OMP; Passession cancels extension requests for secret input.

Sending a message during an OMP turn steers it by default. This keeps its
workers, pending approvals and queued messages intact. If OMP can't accept the
message, Passession won't silently interrupt the turn. Choose **Interrupt**
to replace the work or **Stop** to cancel it.

Stopping a turn also withdraws unread steering and follow-up messages. The
conversation shows the returned text so you can resend it; reattach any images.
A withdrawn message does not run automatically on the next turn.

Conversation rewind switches to OMP's new branch immediately. It keeps the
messages before the selected prompt, not the prompt itself. If the live prompt
cannot be identified uniquely in the saved branch, Passession leaves the
conversation unchanged. Unsaved sessions do not offer rewind.

OMP account usage comes from OMP itself. For each enabled, installed OMP
provider (the built-in `omp` and custom profiles that extend it), the daemon runs
its command with `usage --json` (12 s limit) and `usage accounts --json` (4 s
limit) once per OMP store. Usage shows the provider first, for example
`openai-codex (Oh My Pi)`, then the account, plan, windows, resets, balances and the
time OMP measured them. Windows using the same OMP store and credentials share
quota readings for up to five minutes. Refreshing a quota also updates matching
rows in other open conversations and Settings. Each conversation keeps its own
active account and account switching options. Manual refresh asks OMP to refresh
its own cached quota as well. An agent's usage is narrowed to its current model's provider and uses
that agent's OMP command, environment and resumed profile. A login that OMP disabled
(for example an expired grant) is shown as needing a new sign-in. A host where
OMP is disabled or not installed has no OMP rows and no usage error. OMP's
account inventory lists only OAuth logins, so an API key for a provider without
a usage endpoint has no row. Passession no longer reads OMP's credential
database directly. Disabling Codex or Claude on a host also stops usage checks
for that tool's login, including previously cached accounts. An enabled OMP,
Pi or OpenCode provider can still report its own login independently.
`openai/...` API-key models never borrow a ChatGPT subscription's quota.

In **Settings → Usage**, open the saved reset settings for a directly connected
host to manage Codex and Claude resets. Each enabled OMP provider uses its
own configured command and profile. Providers sharing a profile also share
these settings. Only options supported by that installation appear. Opening
the panel never redeems a reset or changes the policy.

Choose **Ask**, **Automatic** or **Never** per limit. The minimum blocked
time and number of credits to keep constrain automatic use. For Codex,
turn off expiry salvage to allow automatic use only when blocked. Claude
has a salvage horizon but no separate expiry switch. Changes are saved
one at a time to the profile's global OMP settings, not to an individual
conversation or login. A project override can still take precedence.

##### Accounts and controls in OMP agents

For models OMP marks as included in a plan, the picker shows the reported
context window, remote compaction support and any published input/output
list rates per million tokens. List rates are for comparison, not charges
against your plan or this session's reported spend.

The model picker shows the thinking levels OMP reports for each model. An
open session uses its own list, so a project or worker ceiling can make it
shorter. **Persistent** is available only when OMP offers it. Reopening a
conversation uses its saved branch and model preset rather than the last
selection from a different agent. When OMP schedules compaction on resume
or after a model switch, the composer shows the method and token counts.
An arrow points to the target size; a slash separates the current size from
the trigger threshold when OMP doesn't provide a target.

On OMP 19.8.3 and later, the model picker shows whether extended context
and computer use are on and whether OMP reports dictation as available.
These indicators don't start a capture or grant control. **Advisors** lists
each reviewer's status and attached model, including a model that has hit
its quota or failed.

The feature menu offers **Fast** when OMP can change the model's speed.
If the model always uses Fast or doesn't support it, the picker shows that
instead. You can still clear a Fast preference left on by another model.

**Plan mode** applies only to the current session. Turn it on before sending
a task, or use `/plan <task>`. When OMP asks for approval, choose **Open full
plan** to read the host file without answering. Select whether to execute
the plan or refine it, then submit. Reopening or forking starts outside
plan mode.

With the bundled extension, pasting more than 2,000 lines attaches a text
file instead of filling the composer. OMP receives a `local://` reference
when you send it. Set `paste.autoFileThreshold` in OMP settings to change
the line limit, or set it to `0` to keep all text inline. A paste exactly
at the limit stays inline.

The bundled extension can also offer these session controls:

- **Precise** lets OMP check for unfinished work and continue before ending
  a turn. This can use extra tokens. Exit plan, vibe or goal mode first.
- **Quiet job alerts** displays background jobs with no observed progress
  for at least five minutes. This is a PSESS indicator, not a timeout: a
  quiet job can still be working. It never cancels jobs or sends messages.
- **Text tool calls** (OMP 19.8.2+) lets OMP interpret model-written text
  as tool calls or inline edits. Turn it off to allow only structured tool
  calls. The session starts with OMP's configured value; changing it here
  does not edit your project or global settings.

A control is hidden if the running OMP version doesn't provide the necessary
session or job APIs.

When OMP has stored OAuth logins for the current model's provider (for example
two Anthropic accounts, or several logins of OMP's own `kiro` provider), the
agent's feature menu shows an **Account** picker. Picking an
account pins this agent's OMP session to it; **Automatic** releases the pin and
lets OMP's own account ranking choose again. The pin never affects other agents,
and it can only change between turns. Passession loads a small bundled OMP
extension for this. There is no picker when the OMP version lacks the needed
account API, when the configured OMP command loads only trusted extensions
(`--trusted-extension`), disables extensions, runs without tools (`--no-tools`),
or disables extension UI (`--no-ui`). In `rpc-ui`, `--no-ui` does not disable
tool dialogs such as `ask`.

Signing in or out inside an agent, and omp-kiro account or profile changes
(`/kiro-accounts`, `/kiro-profile`, `/kiro-profiles`, `/kiro-model`), refresh the
model list for that agent's workspace without a restart, so newly registered
providers such as omp-kiro's `kiro-<account>-<profile id>` appear in the model
picker. Other workspaces keep their own lists.

OMP agents also accept these commands. They run only from your own input: when
another agent sends a message that starts with one of them, it is delivered to
OMP as that agent's message and is not executed. A running `/bash` or sign-in
does not block other prompts, `/bash-stop` or permission answers.

While a turn is running, you can also send OMP's advertised built-in commands
and aliases, such as `/mcp reload` or `/mcp list`. Results appear as notices.
If a command produces a prompt, OMP queues it as a follow-up. Wait until the
turn finishes for custom commands and skills. An unrecognized command won't
stop the current turn or be sent to the model in its place.

| Command | What it does |
| --- | --- |
| `/pause`, `/resume` | Use **Pause** beside Stop in the message editor, then **Resume** to continue. The session list shows **Paused** and the tab shows a pause icon unless a permission request or error takes priority. Your draft and attachments stay in place. Requires the bundled extension and OMP's pause API. In-flight tools, background processes and workers in separate runtimes can keep running. Stop cancels work rather than pausing it. |
| `/login [provider]` | Without a provider, lists the providers OMP can sign in to; with one, runs OMP's sign-in. Links and questions appear as dialogs. Sign-in steps that OMP does not support over RPC still need OMP's own terminal. |
| `/logout [provider] [account number]` | Lists stored OMP credentials or removes one. |
| `/queue`, `/queue remove <n>`, `/queue promote <n>`, `/queue mode <steering\|follow-up> <all\|one>` | Shows OMP's own queue of steering and follow-up messages and changes it. OMP finds queued messages by their text, so a change is refused when two queued messages are identical or the message is already being delivered. |
| `/reload [tree] [keep]` | OMP 19.7.1 and later: reread context sources and apply changes now. This can break the prompt cache once. Add `keep` to defer changes until the next prompt refresh or `tree` to include live subagents. You can combine both options. Extension hooks and tools still require a restart. |
| `/refresh`, `/reload-plugins` | On OMP 19.7.1 and later these run `/reload` and `/reload keep`, respectively. On earlier versions, `/refresh` applies held changes and `/reload-plugins` reloads plugin sources only when OMP offers those commands. |
| `/compact-cancel` | Cancel the next queued compaction in an idle session. This requires the bundled extension and OMP's cancellation API. It doesn't interrupt a running pass or disable future automatic compaction. |
| `/plan`, `/plan on`, `/plan off`, `/plan <task>` | On OMP 19.8.3 and later, toggle plan mode, set it explicitly, or enter it and start planning a task. OMP can refuse to enter plan mode, for example while a goal is active. |
| `/btw <question>` | Ask a side question without steering the main agent. OMP can read the current conversation and, on 19.8.2 and later, look up files with `read`, `grep` and `glob`. Answers and follow-ups stay in **Side questions**, even when OMP would normally add them to the main conversation. |
| `/btw-reply [@topic] <question>` | Ask a follow-up on the most recently answered topic, or use a topic ID from `/btw-history`. |
| `/btw-history [@topic]` | List OMP's saved side questions or display one conversation, including follow-ups. |
| `/btw-stop` | Cancel the running side question without interrupting the main agent. Only one side question can run per session. |
| `/retry-stop`, `/autoretry [on\|off]` | Stops a pending automatic retry, or shows and sets automatic retry for this session. |
| `/subagents`, `/subagent-steer <id> <message>`, `/subagent-cancel <id>` | Lists OMP's native subagents, sends one guidance, or cancels one. |
| `/bash <command>`, `/bash-stop` | Runs a shell command through OMP; the output is shown as a shell row and added to OMP's context. When OMP saves truncated output, the row includes its `local://` log reference. `/bash-stop` cancels it. |
| `/next-model`, `/next-thinking` | Switches to OMP's next model or thinking level before the next prompt runs. **Auto** lets OMP choose the effort for each turn and stays selected when you reopen the agent. |
| `/todo edit <phase.task> <new text>` | Renames a task in OMP's todo list, keeping its status and notes. OMP's other `/todo` actions work as before. |
| `/fork` or `/fork <entry-id>` | Copies a saved conversation into a new Passession agent without switching the original. Use the OMP entry ID to copy only through that message, including any paired tool results. The new agent inherits the approval mode and features and restores the model and thinking level from the copied history. Works on Linux, macOS and Windows. |
| `/handoff [instructions]` | Replaces the conversation's context with an OMP summary in the same session. The agent shows a "Context handed off" marker, or OMP's reason if it fails. |
| `/handoff --local` | Saves a brief of the conversation to a file on the host without calling a model, and replies with its path or reports that there is no recorded task. On OMP 19.8.3 and later this also works during a turn. The conversation and its context are unchanged. |
| `/clear` | Clears the model's context when the agent is idle without changing sessions or deleting the transcript. The conversation shows a "Context cleared" marker (`clear` on the compaction item's `trigger`), including on reopen or import. |

You don't need to type the side question commands. The speech bubble button in
the composer opens **Side questions**: a column beside the conversation in a
wide pane, or a sheet over it in a narrow pane or on a phone. Questions typed
there continue the latest topic until you choose **New topic**. Select it
again to return to the current topic. Resizing keeps the panel and draft open.
Right-click a message to ask about it or a selection. On a touchscreen, hold
to select text, adjust the handles, then tap the highlight to choose the
selection or the whole message. **Quote in main** inserts the question and
answer into your draft for review, without sending it. Consecutive side
questions share a single line in the conversation. Select it to read the thread.

OMP commands that would replace or delete the session behind an agent
(`/fresh`, `/resume <session>`, `/new`, `/delete`, `/branch`, `/rewind`, `/tree`, and
`/session` actions other than `info` and `pin`) are refused with a message;
open or import another Passession agent instead. `/move` (`/cd`) and `/wt`
(`/worktree`) would move OMP's session without moving the agent's workspace
or its tools. Open an agent in the target folder or worktree instead. `/switch`
only changes the model, so it stays available.

#### Kiro through OMP

The standalone [omp-kiro plugin](https://github.com/emotionbug/omp-kiro) provides Kiro CLI ACP and direct HTTP model transports for OMP. PSESS still runs OMP: its tool loop, permissions, host tools, and subagents remain in control.

Install the ACP integration and its optional PSESS profile:

```bash
kiro-cli login
git clone https://github.com/emotionbug/omp-kiro.git
node omp-kiro/setup.mjs --psess-home "$HOME/.psess"
psess daemon reload --home "$HOME/.psess"
```

Select **Kiro (OMP)** and a discovered model for a new agent. Setup preserves existing defaults and other providers, and does not restart the daemon. The plugin works without PSESS; see its [installation guide and limitations](https://github.com/emotionbug/omp-kiro#readme).

##### Account usage

Kiro credits are a built-in daemon usage source in the upcoming 0.13.18 release.
No external PSESS plugin, Cargo build or `pluginsEnabled` switch is required.
The `omp-kiro` OMP model extension remains separate and is still needed for
OMP-backed Kiro sessions.

```bash
psess usage ls --refresh --home "$HOME/.psess"
psess usage ls --agent AGENT_ID --refresh --home "$HOME/.psess"
```

The source reads the managed HTTP login, not Kiro CLI's ACP credentials.
`kiro-http/...` OMP sessions use their own authentication-store environment;
global reports use the daemon's environment. An expired login is reported as
expired, not zero remaining credits. Usage reads never refresh tokens, rewrite
credentials, purchase credits or change billing. See the OMP extension's
[authentication guide](https://github.com/emotionbug/omp-kiro#credential-storage-and-migration)
for login and custom-store alignment.

##### Several Kiro accounts

omp-kiro 0.6.0 can stay signed in to several accounts at once
(`omp-kiro login --account work`). Each named account is a separate store in
`accounts/<name>.sqlite3` beside the default store. Once a named account exists,
or one account has several Kiro profiles, OMP lists every account profile as its
own model provider, `kiro-<account>-<profile id>/<model>`, with models named
`Kiro · <account> · <profile> · <model>`. Pick one in the **OMP** model picker to
pin an agent to that account and profile; agents on different accounts run side
by side, and an agent profile can keep the choice. A custom `kiro-omp-http`
profile with a fixed `models` list shows only the models it lists.

Usage follows the same stores. The daemon-wide report has one row per signed-in
account, split into one row per profile when an account has several (for example
`Kiro HTTP · work · Personal`). An agent on a pinned model reports exactly that
account profile; a `kiro-http/...` agent still reports the default account's
saved profile. Reading a profile's usage never changes the store's saved
selection.

omp-kiro 0.7.0 adds `ksk_…` API keys and AWS GovCloud Identity Center profiles.
Usage for a saved API key uses the key's region and sends `tokentype: API_KEY`;
an API-key account pinned in OMP is `kiro-<account>-key/<model>`. When
`KIRO_API_KEY` is set in the daemon's environment (daemon-wide report) or an
agent's environment (that agent's report), it replaces the default account's
saved login, exactly as it does for omp-kiro generation; named accounts keep
their saved logins. Set `KIRO_API_REGION` for that key, or the daemon probes the
supported regions and uses the key only when exactly one accepts it. GovCloud
profiles (`arn:aws-us-gov:…`, `us-gov-west-1`, `us-gov-east-1`) are read from
their regional endpoint. A login that omp-kiro marked as disabled after a failed
token refresh is shown as needing a new sign-in and is never sent to Kiro. Each
row stays tied to the login and profile it was found with; after a new login or
another saved profile the old row shows as unavailable rather than another
account's quota. Usage requests opt out of Kiro content sharing.

OMP's own `kiro/...` provider keeps its logins inside
OMP; their credits appear in the OMP rows above, not in the `Kiro HTTP` rows.


#### Other Pi-compatible forks

For other providers that keep Pi's `--mode rpc` API but write sessions somewhere else, extend `pi`, replace the command, and provide the JSONL session directory:

```json
{
  "agents": {
    "providers": {
      "my-pi-fork": {
        "extends": "pi",
        "label": "My Pi Fork",
        "command": ["my-pi-fork"],
        "options": {
          "sessionDir": "~/.my-pi-fork/sessions",
          "rpcTimeoutMs": 60000
        }
      }
    }
  }
}
```

This session directory is also import-only. Launching and resuming still go through the configured command, so this example resumes with `my-pi-fork --mode rpc --session <session-file>`. `options.rpcTimeoutMs` overrides the 60-second Pi control-plane RPC deadline.

---

## Disabling a provider

Set `enabled: false` to hide a provider from the provider list. The provider will not appear in the app or CLI.

```json
{
  "agents": {
    "providers": {
      "copilot": { "enabled": false },
      "codex": { "enabled": false }
    }
  }
}
```

This works for both built-in and custom providers. To re-enable, set `enabled: true` or remove the `enabled` field entirely. Most providers are enabled by default; OMP is intentionally disabled by default and requires `enabled: true`.

---

## ACP providers

The [Agent Client Protocol (ACP)](https://agentclientprotocol.com) is an open standard for communication between editors and AI coding agents — think LSP but for AI agents. Any agent that supports ACP can be added to PSESS as a custom provider.

ACP agents communicate over JSON-RPC 2.0 on stdio. PSESS spawns the agent process and talks to it through stdin/stdout.

PSESS also ships an in-app ACP provider catalog for common agents, including CodeWhale, Cursor, DeepAgents, DimCode, Gemini CLI, Hermes, Qwen Code, and Kimi Code. Most catalog entries create the same `extends: "acp"` provider config shown below. Hoplite activates its [built-in native provider](providers.md#native-ownership) instead.

### Adding a generic ACP provider

Set `extends: "acp"` and provide a `command`:

```json
{
  "agents": {
    "providers": {
      "my-agent": {
        "extends": "acp",
        "label": "My Agent",
        "command": ["my-agent-binary", "--acp"],
        "env": {
          "MY_API_KEY": "..."
        }
      }
    }
  }
}
```

Required fields for ACP providers:

- `extends: "acp"`
- `label`
- `command` — the command to spawn the agent process (must support ACP over stdio)

When PSESS tool injection is enabled, ACP providers receive the shared tool catalog through the
MCP fallback because ACP exposes `mcpServers`, not PSESS's native tool interface. This catalog
includes delegation to connected daemons, not local subagent creation; local subagents are a
capability of the provider. Some ACP adapters cannot create sessions when `mcpServers` is
non-empty. Disable injected MCP for those providers with `options.supportsMcpServers: false`:

```json
{
  "agents": {
    "providers": {
      "my-agent": {
        "extends": "acp",
        "label": "My Agent",
        "command": ["my-agent", "acp"],
        "options": {
          "supportsMcpServers": false
        }
      }
    }
  }
}
```

ACP agents execute filesystem operations in their own environment by default,
while terminal operations run through PSESS on the host. To customize which
operations PSESS handles, configure client capabilities in provider options:

```json
{
  "agents": {
    "providers": {
      "container-agent": {
        "extends": "acp",
        "label": "Container Agent",
        "command": ["container-agent", "acp"],
        "options": {
          "clientCapabilities": {
            "fs": {
              "readTextFile": false,
              "writeTextFile": false
            },
            "terminal": false
          }
        }
      }
    }
  }
}
```

When an agent runs in a container or remote environment that manages its own
terminal, set `terminal: false` to keep command execution inside the agent
container. When delegating filesystem operations to PSESS (`fs.readTextFile: true`
or `fs.writeTextFile: true`), ensure the agent and PSESS share equivalent
absolute workspace paths.

### Generic ACP diagnostics

PSESS diagnostics for `extends: "acp"` providers report the configured command, resolved launcher binary, version output, ACP `initialize`, ACP `session/new`, model count, modes, and final status.

For package-runner commands such as `npx -y @google/gemini-cli --acp`, the version probe keeps the package spec and runs `npx -y @google/gemini-cli --version`. This diagnoses the actual agent package instead of only proving that `npx` exists.

ACP probes use short timeouts and browser-suppression environment variables so agents that enter an auth/browser flow fail as a diagnostic error instead of hanging the provider screen.

### Example: Google Gemini CLI

[Gemini CLI](https://github.com/google-gemini/gemini-cli) supports ACP via the `--acp` flag.

1. Install: `npm install -g @google/gemini-cli` or see [Gemini CLI docs](https://github.com/google-gemini/gemini-cli)
2. Authenticate with Google (Gemini CLI handles its own auth)
3. Add to config.json:

```json
{
  "agents": {
    "providers": {
      "gemini": {
        "extends": "acp",
        "label": "Google Gemini",
        "command": ["gemini", "--acp"]
      }
    }
  }
}
```

Ref: [Gemini CLI ACP mode docs](https://github.com/google-gemini/gemini-cli/blob/main/docs/cli/acp-mode.md)

### Example: Hermes (Nous Research)

[Hermes](https://github.com/NousResearch/hermes-agent) is an open-source coding agent by Nous Research with persistent memory and multi-provider LLM support. It supports ACP via the `acp` subcommand.

1. Install: `curl -fsSL https://raw.githubusercontent.com/NousResearch/hermes-agent/main/scripts/install.sh | bash`
2. Install ACP support: `pip install -e '.[acp]'`
3. Configure Hermes credentials in `~/.hermes/`
4. Add to config.json:

```json
{
  "agents": {
    "providers": {
      "hermes": {
        "extends": "acp",
        "label": "Hermes",
        "description": "Nous Research self-improving AI agent",
        "command": ["hermes", "acp"]
      }
    }
  }
}
```

Ref: [Hermes ACP docs](https://hermes-agent.nousresearch.com/docs/user-guide/features/acp)

### How ACP providers work in PSESS

When you launch an agent with an ACP provider:

1. PSESS spawns the process using the configured `command`
2. Sends an `initialize` JSON-RPC request over stdin
3. The agent responds with its capabilities, available modes, and models
4. PSESS creates a session and sends prompts through the ACP protocol
5. The agent streams responses, tool calls, and permission requests back over stdout

Every ACP provider exposes an **Auto Accept** toggle. Enable it per session to let PSESS approve
ACP permission requests without surfacing each prompt. If the provider sends no allow option,
PSESS leaves the request for you to answer. Unattended agents enable Auto Accept unless you
explicitly disable it.

Models and modes are discovered dynamically at runtime from the agent process. If you want to override the model list (e.g., to curate which models appear in the UI), use the `models` field:

```json
{
  "agents": {
    "providers": {
      "my-agent": {
        "extends": "acp",
        "label": "My Agent",
        "command": ["my-agent", "--acp"],
        "models": [
          { "id": "fast-model", "label": "Fast", "isDefault": true },
          { "id": "smart-model", "label": "Smart" }
        ]
      }
    }
  }
}
```

Profile models (defined in config.json) completely replace runtime-discovered models when present.

If you want to keep runtime-discovered models and add or relabel a few entries, use `additionalModels` instead.

Example: add an experimental model while keeping every model the provider discovers at runtime:

```json
{
  "agents": {
    "providers": {
      "my-agent": {
        "extends": "acp",
        "label": "My Agent",
        "command": ["my-agent", "--acp"],
        "additionalModels": [
          { "id": "experimental-model", "label": "Experimental", "isDefault": true }
        ]
      }
    }
  }
}
```

Example: relabel a discovered model without replacing the full list:

```json
{
  "agents": {
    "providers": {
      "my-agent": {
        "extends": "acp",
        "label": "My Agent",
        "command": ["my-agent", "--acp"],
        "additionalModels": [{ "id": "provider/model-id", "label": "My Preferred Label" }]
      }
    }
  }
}
```

When an `additionalModels` entry has the same `id` as a discovered model, it updates that model in place.

---

## Provider override reference

Every entry under `agents.providers` accepts these fields:

| Field              | Type                      | Required          | Description                                                        |
| ------------------ | ------------------------- | ----------------- | ------------------------------------------------------------------ |
| `extends`          | `string`                  | Yes (custom only) | Built-in provider ID to inherit from, or `"acp"`                   |
| `label`            | `string`                  | Yes (custom only) | Display name in the UI                                             |
| `description`      | `string`                  | No                | Short description shown in the UI                                  |
| `command`          | `string[]`                | Yes (ACP only)    | Command to spawn the agent process                                 |
| `env`              | `Record<string, string>`  | No                | Environment variables to set for the agent process                 |
| `options`          | `Record<string, unknown>` | No                | Provider-specific options such as `supportsMcpServers: false`      |
| `models`           | `ProviderProfileModel[]`  | No                | Static model list (overrides runtime discovery)                    |
| `additionalModels` | `ProviderProfileModel[]`  | No                | Static model additions (merged with runtime discovery or `models`) |
| `disallowedTools`  | `string[]`                | No                | Tool names to disable for this provider (e.g. `["WebSearch"]`)     |
| `enabled`          | `boolean`                 | No                | Set to `false` to hide the provider (default: `true`)              |
| `order`            | `number`                  | No                | Sort order in the provider list                                    |

### Model definition

Each entry in the `models` array:

| Field             | Type               | Required | Description                           |
| ----------------- | ------------------ | -------- | ------------------------------------- |
| `id`              | `string`           | Yes      | Model identifier sent to the provider |
| `label`           | `string`           | Yes      | Display name in the UI                |
| `description`     | `string`           | No       | Short description                     |
| `isDefault`       | `boolean`          | No       | Mark as the default model selection   |
| `thinkingOptions` | `ThinkingOption[]` | No       | Available thinking/reasoning levels   |

### Thinking option

| Field         | Type      | Required | Description                         |
| ------------- | --------- | -------- | ----------------------------------- |
| `id`          | `string`  | Yes      | Thinking option identifier          |
| `label`       | `string`  | Yes      | Display name                        |
| `description` | `string`  | No       | Short description                   |
| `isDefault`   | `boolean` | No       | Mark as the default thinking option |

### Claude settings.json model discovery

The built-in `claude` provider includes new concrete Claude model IDs reported by Claude Code. It also reads the top-level `model` field in `~/.claude/settings.json` and the `env` keys `ANTHROPIC_MODEL`, `ANTHROPIC_DEFAULT_MODEL`, `ANTHROPIC_SMALL_FAST_MODEL`, and `ANTHROPIC_DEFAULT_<FAMILY>_MODEL` (for example, `ANTHROPIC_DEFAULT_OPUS_MODEL`). Display names and other environment settings are not treated as model IDs.

This lets users who already configured Claude Code for Bedrock, OpenRouter, ollama, Z.AI, or another Anthropic-compatible gateway select the exact model ID in PSESS. Explicit model IDs are passed unchanged to Claude Code, even when the same string is a compatibility alias for a built-in model. When `agents.providers.claude.models` is set it **replaces** the built-in and discovered model lists; use `agents.providers.claude.additionalModels` to keep them and append curated entries on top.

### Gotcha: `extends: "claude"` with third-party endpoints

When a custom provider extends `"claude"` but points `ANTHROPIC_BASE_URL` at a non-Anthropic API (Z.AI, Alibaba/Qwen, proxies), the Claude Agent SDK may try to use Anthropic-only server-side tools like `WebSearch`. Third-party APIs don't support these tools, causing errors.

Use `disallowedTools` to disable unsupported tools:

```json
{
  "agents": {
    "providers": {
      "my-proxy": {
        "extends": "claude",
        "label": "My Proxy",
        "env": {
          "ANTHROPIC_BASE_URL": "https://my-proxy.example.com/v1"
        },
        "disallowedTools": ["WebSearch"]
      }
    }
  }
}
```

### Valid `extends` values

Built-in providers: `claude`, `codex`, `copilot`, `opencode`, `pi`, `omp`

Special value: `acp` — creates a generic ACP provider (requires `command`)

### Full example

A config.json with multiple custom providers:

```json
{
  "version": 1,
  "agents": {
    "providers": {
      "copilot": { "enabled": false },

      "zai": {
        "extends": "claude",
        "label": "ZAI",
        "env": {
          "ANTHROPIC_AUTH_TOKEN": "<zai-api-key>",
          "ANTHROPIC_BASE_URL": "https://api.z.ai/api/anthropic",
          "API_TIMEOUT_MS": "3000000"
        },
        "disallowedTools": ["WebSearch"],
        "models": [
          { "id": "glm-4.5-air", "label": "GLM 4.5 Air" },
          { "id": "glm-5-turbo", "label": "GLM 5 Turbo", "isDefault": true },
          { "id": "glm-5.1", "label": "GLM 5.1" }
        ]
      },

      "qwen": {
        "extends": "claude",
        "label": "Qwen (Alibaba)",
        "env": {
          "ANTHROPIC_AUTH_TOKEN": "sk-sp-<coding-plan-key>",
          "ANTHROPIC_BASE_URL": "https://coding-intl.dashscope.aliyuncs.com/apps/anthropic"
        },
        "disallowedTools": ["WebSearch"],
        "models": [
          { "id": "qwen3.5-plus", "label": "Qwen 3.5 Plus", "isDefault": true },
          { "id": "qwen3-coder-next", "label": "Qwen 3 Coder Next" }
        ]
      },

      "gemini": {
        "extends": "acp",
        "label": "Google Gemini",
        "command": ["gemini", "--acp"]
      },

      "hermes": {
        "extends": "acp",
        "label": "Hermes",
        "command": ["hermes", "acp"]
      }
    }
  }
}
```
