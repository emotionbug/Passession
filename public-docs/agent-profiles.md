---
title: Agent profiles
description: Save agent settings for one-click selection and note when to use them.
nav: Agent profiles
order: 32
category: Orchestration
---

# Agent profiles

Save the settings you use together as a named profile. Choose **UI work**, **Planning**, or **Review** when creating an agent instead of selecting its model, thinking level, and mode each time.

- **For you:** one selection applies the saved provider, model, mode, thinking level, and available feature settings.

## Create a profile

1. Open **Settings → your host → Agents → Agent profiles**.
2. Select **New profile** and give it a name, such as **UI work**.
3. Choose its provider, model, mode, thinking level, and any available features.
4. Fill in **When to use** with the kind of work this profile should handle.
5. Select **Save**.

Profiles are saved on that host. The available settings depend on the provider and model you choose.

## Apply settings in one click

When creating an agent, open the model picker and select a saved profile under **Profiles**. Paseo applies its settings together; you can still adjust them before sending your prompt.

Changing a saved profile affects future selections. It does not update agents you already launched.

## Guide selection with notes

Use **When to use** to record the kinds of work each profile suits. The app and owner MCP can
access saved profiles on that host. Agent-bound Paseo tools cannot look them up, and provider-native
subagent tools use their own settings.

Give each profile a clear specialty:

| Profile  | Example notes                                                                                |
| -------- | -------------------------------------------------------------------------------------------- |
| UI work  | Use for components, layout, styling, and visual polish.                                      |
| Planning | Use for architecture, investigating root causes, and comparing implementation approaches.    |
| Review   | Use for independent review of diffs, correctness, missing tests, and unnecessary complexity. |

Each profile can use a different provider and model, or different settings for the same model.

For a [remote launch](/docs/orchestration-workflows#work-on-another-machine), specify the desired
settings and have the agent confirm the model with `list_remote_models` on the destination.
Put the worker's actual assignment in its task prompt, not in the profile notes.

See [Common workflows](/docs/orchestration-workflows) for delegation examples or the [MCP reference](/docs/mcp#agent-profiles) for the tool interface.
