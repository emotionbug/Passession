import { lstat } from "node:fs/promises";
import { join } from "node:path";

// Installed only on restricted launches. Role gates narrow calls, not OS access.
// Check every component on each call; an external rename can still race execution.
const policy = /*__PASEO_POLICY__*/ null;
const projectApprovals = /*__PASEO_PROJECT__*/ false;

// Route direct publishing calls to Passession's one-shot review. This is a
// tool-call guard, not a sandbox for arbitrary programs or shell aliases.
function requireProjectReview({ toolName, input }) {
  const direct = /(?:^|[._/-])(?:commit|push|publish|create_release|publish_release)(?:$|[._/-])/i;
  const publish = /\b(?:git(?:\.exe)?\b[^\r\n;&|]*\s(?:commit|push)|(?:gh|glab)\s+release\s+(?:create|upload|edit)|(?:npm|pnpm|yarn|cargo|bun)\s+publish)\b/i;
  if (direct.test(toolName) || (typeof input?.command === "string" && publish.test(input.command))) {
    return { block: true, reason: "Project rules require separate approval. Ask the user to review this action in Passession release tools." };
  }
}

async function ownsFile(cwd, path) {
  if (!policy.files.includes(path)) return false;
  let current = cwd;
  const parts = path.split("/");
  for (const [index, part] of parts.entries()) {
    current = join(current, part);
    try {
      const stat = await lstat(current);
      if (stat.isSymbolicLink()) return false;
      if (index === parts.length - 1) return stat.isFile() && stat.nlink === 1;
      if (!stat.isDirectory()) return false;
    } catch (error) {
      return error.code === "ENOENT";
    }
  }
  return false;
}

const blocked = { block: true, reason: "This call is outside the assigned Passession role or file scope." };
const reader = ["read", "grep", "glob", "yield"];
const scout = [...reader, "find", "ast_grep", "web_search"];

// OMP 19.5 rebinds the extension in every task session. Only a first-level
// implementation, verification or general worker uses its native tool set.
function scope(agent) {
  if (agent.kind === "main") return policy.tools;
  if (agent.depth === 1) {
    switch (policy.workers[agent.name]) {
      case "scout": return scout;
      case "explore":
      case "review": return reader;
      case "task":
      case "implement":
      case "verify": return null;
    }
  }
  return [];
}

function admitted(tools, name) {
  return tools === null ? name !== "task" : tools.includes(name);
}

function overrides(item) {
  return item.model != null || item.effort != null || item.tools != null;
}

function validWorker(item) {
  return typeof item?.agent === "string" && Object.hasOwn(policy.workers, item.agent) && !overrides(item);
}

async function guard({ toolName, input }, ctx) {
  if (!admitted(scope(ctx.agent), toolName)) return blocked;
  if (ctx.agent.kind !== "main") return;
  if (toolName === "write" && !await ownsFile(ctx.cwd, input?.path)) return blocked;
  if (toolName === "task") {
    if (input?.tasks === undefined) return validWorker(input) ? undefined : blocked;
    if (input.agent !== undefined || overrides(input) || !Array.isArray(input.tasks) ||
        !input.tasks.length || !input.tasks.every(validWorker)) return blocked;
  }
}

// The RPC state exposes neither the running jobs nor explicit OAuth affinity.
const command = "__PASEO_ACCOUNT_COMMAND__";

export default function paseoOmp(pi) {
  if (projectApprovals) pi.on("tool_call", requireProjectReview);
  if (policy) {
    // --tools alone does not exclude OMP's auto-activated tools. Narrow the
    // existing set, never activate a tool disabled by the provider or user.
    const restrict = async (_event, ctx) => {
      const tools = scope(ctx.agent);
      const active = pi.getActiveTools();
      const allowed = active.filter(name => admitted(tools, name));
      if (allowed.length !== active.length) await pi.setActiveTools(allowed);
    };
    pi.on("session_start", restrict);
    pi.on("session_switch", restrict);
    pi.on("tool_call", guard);
    pi.on("before_subagent_spawn", (event, ctx) => {
      if (ctx.agent.kind !== "main" || event.invocationKind !== "task" ||
          !Object.hasOwn(policy.workers, event.agent)) return blocked;
    });
  }
  // Keep native ids in this process. A recycled id must not inherit a Stop
  // action from an old run, even if the client missed the intervening removal.
  const jobs = new Map();
  const recent = new Map();
  const calls = new Map();
  const observed = new Map();
  let timer;
  let lastRunning = "[]";
  let lastRecent = "[]";
  const terminal = new Set(["completed", "failed", "cancelled"]);
  const preview = text => typeof text === "string" && text.length > 1024
    ? text.slice(0, 1023).replace(/[\uD800-\uDBFF]$/, "") + "…" : text;
  const identity = job => JSON.stringify([job.id, job.type, job.startTime]);
  function remember(map, key, value, limit = 24) {
    map.delete(key);
    map.set(key, value);
    if (map.size > limit) map.delete(map.keys().next().value);
  }
  function contentText(content) {
    if (typeof content === "string") return content;
    return Array.isArray(content)
      ? content.filter(part => part?.type === "text" && typeof part.text === "string").map(part => part.text).join("\n")
      : undefined;
  }
  function log(text, truncated = false) {
    if (typeof text !== "string" || !text) return {};
    const limit = 4096;
    const output = text.slice(-limit).replace(/^[\uDC00-\uDFFF]/, "");
    return { output, outputTruncated: truncated || text.length > limit };
  }
  function publish(ctx) {
    if (!ctx.hasUI) return;
    const snapshot = ctx.getAsyncJobSnapshot?.();
    const running = new Map();
    for (const job of [...(snapshot?.running ?? []), ...(snapshot?.recent ?? [])]) {
      if (job.type === "task" || (job.status !== "running" && !terminal.has(job.status))) continue;
      const key = identity(job);
      const notes = observed.get(key);
      const row = {
        jobId: job.id,
        type: job.type,
        description: preview(job.intent || job.label || job.command || job.type),
        command: preview(job.command),
        status: job.status,
        startedAtMs: job.startTime,
        finishedAtMs: job.endTime,
        // Like OMP's inspector (session/async-job-views.ts), a successful
        // managed bash job is an exit 0; a missing failure code is unknown.
        ...(job.status === "completed" && job.type === "bash" ? { exitCode: 0 } : {}),
        ...notes,
      };
      if (job.status === "running") {
        const previous = jobs.get(job.id);
        row.token = previous?.key === key ? previous.token : crypto.randomUUID();
        running.set(job.id, { key, token: row.token, row });
      } else {
        if (!recent.has(key)) remember(recent, key, row);
        else recent.set(key, { ...recent.get(key), ...row });
      }
    }
    jobs.clear();
    for (const [id, entry] of running) jobs.set(id, entry);
    const live = JSON.stringify([...jobs.values()].map(entry => entry.row));
    const settled = JSON.stringify([...recent.values()]);
    if (live !== lastRunning || settled !== lastRecent) {
      const history = settled === lastRecent ? "[]" : settled;
      ctx.ui.setStatus(command, `{"running":${live},"recent":${history}}`);
      lastRunning = live;
      lastRecent = settled;
    }
  }

  function watch(_event, ctx) {
    if (!ctx.hasUI) return;
    if (timer) ctx.clearTimer(timer);
    jobs.clear();
    recent.clear();
    calls.clear();
    observed.clear();
    publish(ctx);
    // OMP unrefs this timer and clears it on session_shutdown.
    timer = ctx.setInterval(() => publish(ctx), 500);
  }

  function observeTool(event, ctx) {
    if (!ctx.hasUI) return;
    // OMP's wait/cancel snapshots carry a structured result per job. They
    // consume the corresponding automatic deliveries and can arrive first.
    const results = event.result?.details?.jobs;
    if (Array.isArray(results) && (event.toolName === "wait" || event.toolName === "cancel")) {
      publish(ctx);
      for (const item of results) {
        if (!terminal.has(item.status) || item.type === "task" ||
            !Number.isSafeInteger(item.settledAtMs) || !Number.isSafeInteger(item.durationMs)) continue;
        const startTime = item.settledAtMs - item.durationMs;
        const key = identity({ id: item.id, type: item.type, startTime });
        const notes = {
          ...observed.get(key),
          ...log(item.resultText ?? item.errorText, item.meta?.truncation != null),
          ...(Number.isInteger(item.exitCode) ? { exitCode: item.exitCode } : {}),
        };
        remember(observed, key, notes);
        remember(recent, key, {
          jobId: item.id,
          type: item.type,
          status: item.status,
          description: preview(item.intent || item.label || item.type),
          startedAtMs: startTime,
          finishedAtMs: item.settledAtMs,
          ...recent.get(key),
          ...notes,
        });
      }
    }
    if (event.toolName !== "bash") return;
    const call = calls.get(event.toolCallId);
    if (!call) return;
    const result = event.result ?? event.partialResult;
    const id = result?.details?.async?.jobId ?? call.id;
    if (typeof id !== "string") return;
    const snapshot = ctx.getAsyncJobSnapshot?.();
    const job = snapshot?.running.find(job => job.id === id) ?? snapshot?.recent.find(job => job.id === id);
    if (job?.type !== "bash") return;
    const key = identity(job);
    if (call.key !== undefined && call.key !== key) return;
    call.id = id;
    call.key = key;
    const exactCommand = typeof call.command === "string" && job.command === call.command && call.command.length <= 240 &&
      call.command.trim() === call.command && !/[\x00-\x1f\x7f]/.test(call.command);
    remember(observed, key, {
      ...observed.get(key),
      // Only the native tool invocation proves the command's working directory;
      // child shells may have been launched from an entirely different cwd.
      ...(call.defaultCwd && exactCommand ? { rerunCwd: ctx.cwd } : {}),
      toolCallId: event.toolCallId,
      ...log(contentText(result?.content), result?.details?.meta?.truncation != null),
      ...(Number.isInteger(result?.details?.exitCode) ? { exitCode: result.details.exitCode } : {}),
    });
  }

  function observeDelivery({ message }, ctx) {
    if (!ctx.hasUI || message?.role !== "custom" || message.customType !== "async-result") return;
    const rows = message.details?.jobs;
    if (!Array.isArray(rows)) return;
    publish(ctx);
    for (const result of rows) {
      const matches = [...recent.entries()].filter(([, row]) =>
        row.jobId === result.jobId && row.type === result.type && row.status === result.status &&
        (result.durationMs === undefined || row.finishedAtMs - row.startedAtMs === result.durationMs));
      if (matches.length !== 1) continue;
      const [key, row] = matches[0];
      // A batch has no structured per-job body. Don't assign any of its text
      // to an individual job: a command can print another job's delimiter.
      const body = rows.length === 1 ? contentText(message.content) : undefined;
      const marker = "Resume your work using the result below.\n";
      const start = body?.indexOf(marker) ?? -1;
      const end = body?.lastIndexOf("</system-notice>") ?? -1;
      const output = start >= 0 && end >= start + marker.length
        ? body.slice(start + marker.length, end).trimEnd()
        : undefined;
      const notes = {
        ...observed.get(key),
        ...log(output, result.meta?.truncation != null),
        ...(Number.isInteger(result.exitCode) ? { exitCode: result.exitCode } : {}),
      };
      remember(observed, key, notes);
      recent.set(key, { ...row, ...notes });
    }
    publish(ctx);
  }

  function usageSnapshot(ctx, provider, sessionId) {
    if (ctx.sessionManager?.getSessionId?.() !== sessionId) return null;
    const storage = ctx.modelRegistry?.authStorage;
    const sticky = storage?.sessions?.sticky?.(provider, sessionId);
    const models = new Map();
    let leaf = ctx.sessionManager.getLeafId?.();
    let visited = 0;
    let totalTokens = 0;
    let missingUsage = false;
    const forked = !!ctx.sessionManager.getHeader?.()?.parentSession;
    // Read active-branch records, not abandoned branches or child totals
    // folded into a parent's Task result. Forks are tagged for aggregation.
    for (; leaf && visited < 2048; visited++) {
      const entry = ctx.sessionManager.getEntry?.(leaf);
      if (!entry) break;
      leaf = entry.parentId;
      const call = entry.type === "message" && entry.message?.role === "assistant"
        ? entry.message : entry.type === "model_usage" ? entry : undefined;
      if (!call || typeof call.provider !== "string" || typeof call.model !== "string") continue;
      const tokens = call.usage?.totalTokens;
      if (!Number.isSafeInteger(tokens) || tokens < 0 || call.usage.tokensMissing) {
        missingUsage = true;
        continue;
      }
      if (tokens === 0) continue;
      totalTokens += tokens;
      const model = `${call.provider}/${call.upstreamModel || call.model}`.slice(0, 256);
      models.set(model, (models.get(model) ?? 0) + tokens);
    }
    return {
      // "sticky" honors runtime/env overrides, unlike the explicit pin alone.
      active: Number.isSafeInteger(sticky?.credentialId) ? sticky.credentialId : null,
      models: [...models].sort((a, b) => b[1] - a[1]).slice(0, 12)
        .map(([model, tokens]) => ({ model, tokens })),
      totalTokens,
      partial: !!leaf || missingUsage || models.size > 12,
      forked,
    };
  }

  const control = {
    description: "Passession internal session control",
    async handler(args, ctx) {
      const { requestId, provider, sessionId, credentialId, cancelToken, readUsage, taskSnapshot, cancelTasks } = JSON.parse(
        Buffer.from(args, "base64url").toString("utf8"),
      );
      if (typeof requestId !== "string") return;
      const reply = (result) =>
        ctx.ui.notify("PASEO_COMMAND_RESULT " + JSON.stringify({ requestId, result }), "info");
      const fail = (error) =>
        ctx.ui.notify("PASEO_COMMAND_RESULT " + JSON.stringify({ requestId, ok: false, error }), "info");
      if (taskSnapshot || cancelTasks) {
        // cancel_subagent stops the live session and its descendants. Stop
        // the owner's task job too: otherwise even an aborted task delivers
        // a failure to the parent. Queued jobs may not have a session yet.
        const tasks = ctx.getAsyncJobSnapshot()?.running.filter(job => job.type === "task") ?? [];
        if (taskSnapshot) return reply(tasks.map(job => [job.agentId ?? job.id, identity(job)]));
        const captured = new Set(cancelTasks);
        let failed = false;
        for (const job of tasks) {
          if (captured.has(identity(job)) && !ctx.cancelAsyncJob(job.id)) failed = true;
        }
        return failed ? fail("OMP could not stop a background task.") : reply(true);
      }
      if (cancelToken !== undefined) {
        publish(ctx);
        for (const [id, job] of jobs) {
          if (job.token !== cancelToken) continue;
          const cancelled = ctx.cancelAsyncJob(id);
          publish(ctx);
          if (cancelled && jobs.get(id)?.token !== cancelToken) return reply(true);
          return fail("OMP could not stop this background job.");
        }
        return fail("This background job is no longer running.");
      }
      if (readUsage === true) {
        try {
          return reply(provider === ctx.model?.provider ? usageSnapshot(ctx, provider, sessionId) : null);
        } catch {
          return reply(null);
        }
      }
      const storage = ctx.modelRegistry?.authStorage;
      const sessions = storage?.sessions;
      if (
        typeof provider !== "string" || typeof sessionId !== "string" ||
        provider !== ctx.model?.provider || typeof sessions?.get !== "function" ||
        typeof sessions.pin !== "function" || typeof sessions.release !== "function" ||
        typeof storage?.oauth?.accounts !== "function" ||
        typeof storage?.credentials?.reload !== "function"
      ) {
        if (credentialId === undefined) return reply(null);
        return fail("This OMP runtime does not expose native OAuth account selection.");
      }
      try {
        await storage.credentials.reload();
        if (provider !== ctx.model?.provider) return fail("The current OMP provider changed.");
        const accounts = storage.oauth.accounts(provider, sessionId);
        if (credentialId !== undefined) {
          if (!ctx.isIdle()) return fail("Wait for the current OMP turn to end before changing accounts.");
          if (credentialId === null) {
            if (sessions.get(provider, sessionId)?.explicit === true) sessions.release(provider, sessionId);
          } else if (!accounts.some((account) => account.credentialId === credentialId) ||
                     !sessions.pin(provider, sessionId, credentialId)) {
            return fail("The selected OAuth account is no longer available to pin.");
          }
        }
        const pin = sessions.get(provider, sessionId);
        // A missing usage reader must not turn a successful pin into an
        // apparent failure after the credential has already changed.
        let usage;
        try {
          usage = usageSnapshot(ctx, provider, sessionId);
        } catch {
          usage = null;
        }
        reply({
          explicit: pin?.type === "oauth" && pin.explicit === true ? pin.credentialId : null,
          usage,
          accounts: accounts.map((account) => {
            const label = account.email || account.accountId || account.projectId ||
              account.enterpriseUrl || `OAuth credential #${account.credentialId}`;
            const org = account.orgName || account.orgId;
            return {
              id: account.credentialId,
              label: org && org !== label ? `${label} (${org})` : label,
            };
          }),
        });
      } catch {
        fail("OMP could not read or change this session's OAuth account.");
      }
    },
  };
  // The RPC runner binds the real UI (or a no-op context for headless hosts)
  // before session_start. Do not advertise a command that cannot reply.
  pi.on("session_start", (_event, ctx) => {
    if (ctx.hasUI) pi.registerCommand(command, control);
    watch(_event, ctx);
  });
  pi.on("session_switch", watch);
  pi.on("tool_execution_start", (event, ctx) => {
    if (!ctx.hasUI || event.toolName !== "bash" || typeof event.args?.command !== "string") return;
    remember(calls, event.toolCallId, {
      command: event.args.command.length <= 240 ? event.args.command : undefined,
      defaultCwd: event.args.cwd === undefined && event.args.session === undefined,
    }, 64);
  });
  pi.on("tool_execution_update", observeTool);
  pi.on("tool_execution_end", (event, ctx) => {
    observeTool(event, ctx);
    if (ctx.hasUI) publish(ctx);
  });
  pi.on("message_end", observeDelivery);
}
