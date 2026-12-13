---
title: Codex
description: Run Codex in PSESS using the official Codex CLI and your existing OpenAI account.
nav: Codex
order: 24
category: Providers
---

# Codex

PSESS runs Codex through the official `codex` CLI and its app-server interface.

## Does Codex cost extra in PSESS?

No. PSESS does not add a charge for Codex. Sign in to the Codex CLI with ChatGPT to use the access included with your ChatGPT plan, or sign in with an API key for usage billed through your OpenAI Platform account.

Your plan's normal Codex limits and OpenAI's standard API pricing still apply.

## Getting started

Install the [Codex CLI](https://learn.chatgpt.com/docs/codex/cli) on the machine running PSESS:

```bash
npm install -g @openai/codex
```

Sign in with ChatGPT for subscription access:

```bash
codex login
```

Or sign in with an API key for usage billed through your OpenAI Platform account:

```bash
# macOS or Linux
printenv OPENAI_API_KEY | codex login --with-api-key
```

```powershell
# Windows PowerShell
$env:OPENAI_API_KEY | codex login --with-api-key
```

Then confirm the CLI starts:

```bash
codex
```

PSESS uses this installation and its existing authentication when you start a Codex agent.

## Codex is missing in PSESS

The ChatGPT desktop app and the Codex CLI are separate installs. Installing the desktop app does not make the `codex` command available to PSESS.

Check whether the CLI is on your `PATH`:

```bash
# macOS or Linux
which -a codex

# Windows
where.exe codex
```

If the command is not found:

1. Install the [Codex CLI](https://learn.chatgpt.com/docs/codex/cli).
2. Sign in with ChatGPT or an API key using the commands above. See [Codex authentication](https://learn.chatgpt.com/docs/auth).
3. Restart PSESS if its daemon was already running when you installed the CLI.
4. In PSESS, open **Settings → Providers → Codex** and select **Refresh**.

The provider should become available once PSESS can find and start the `codex` command.

## Use Codex in an external terminal

For the standard Codex CLI experience, open a terminal on the daemon host, change to the checkout and run `codex`. Use your own terminal or a PSESS **Terminal** session (**New session → Launch → Terminal**); project script PTYs remain supported with read-only logs.

## See also

- [Supported providers](/docs/supported-providers), for other agents you can run alongside Codex.
- [Custom providers](/docs/custom-providers), for custom binaries, third-party endpoints, or multiple Codex profiles.
- [PSESS vs Codex app](/alternatives/codex-app), for a feature comparison.
