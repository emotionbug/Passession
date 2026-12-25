import { lstat } from "node:fs/promises";
import { join } from "node:path";
import * as omp from "@oh-my-pi/pi-coding-agent";

// Installed only on restricted launches. Role gates narrow calls, not OS access.
// Check every component on each call; an external rename can still race execution.
const policy = /*__PSESS_POLICY__*/ null;
const projectApprovals = /*__PSESS_PROJECT__*/ false;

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
const command = "__PSESS_ACCOUNT_COMMAND__";
const initial = JSON.parse(process.env.PSESS_OMP_INITIAL_CONTROLS ?? "{}");

// OMP maps this literal import to its own agent-loop singleton. Passession
// runs one RPC process per session, including that session's workers.
const pauseGate = (await import("@oh-my-pi/pi-agent-core").catch(() => undefined))?.agentPauseGate;
const canPause = typeof pauseGate?.paused === "boolean" &&
  typeof pauseGate.pause === "function" && typeof pauseGate.resume === "function";

// Older hosts may lack the registry export or this particular setting. Use
// the host's own handle so OMP's live tool-call listeners see the override.
const registry = typeof omp.Settings?.prototype?.onEffectiveChange === "function"
  ? await import("@oh-my-pi/pi-coding-agent/config/registry").catch(() => undefined)
  : undefined;
const textToolCalls = registry?.lookup?.("tools.textToolCalls");
const pasteThreshold = registry?.lookup?.("paste.autoFileThreshold");
const supportsTextToolCalls = session => textToolCalls?.type === "boolean" &&
  typeof textToolCalls.get === "function" && typeof textToolCalls.override === "function" &&
  typeof session?.settings?.onEffectiveChange === "function";

export default function psessOmp(pi) {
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
  // RPC has no TUI mode controller. Only use the SDK handle for this exact
  // session, never the registry's first agent (several sessions can coexist).
  function ownedSession(ctx) {
    if (ctx.agent.kind !== "main") return;
    const session = omp.AgentRegistry?.global().get(ctx.agent.id)?.session;
    if (session?.sessionManager === ctx.sessionManager) return session;
  }

  // OMP's delta filter covers the main session only. Use the same root bus
  // (including nested workers) and RPC writer as its native events subscription.
  // Neither handle is guaranteed by the SDK; without both, keep native events.
  let unsubscribeChildren;
  function watchChildren(ctx) {
    const tools = ownedSession(ctx)?.getToolByName?.("task")?.session;
    const channel = omp.TASK_SUBAGENT_EVENT_CHANNEL;
    if (tools?.sessionManager !== ctx.sessionManager || typeof tools?.subagentEventBus?.on !== "function" ||
        typeof channel !== "string" || typeof ctx.ui.output !== "function") return;
    const sessionId = ctx.sessionManager.getSessionId();
    unsubscribeChildren?.();
    unsubscribeChildren = tools.subagentEventBus.on(channel, payload => {
      if (payload?.event?.type !== "message_end" || ctx.sessionManager.getSessionId() !== sessionId) return;
      ctx.ui.output({ type: "psess_omp_child", key: command, payload });
    });
    ctx.ui.output({ type: "psess_omp_child", key: command, ready: true });
  }

  function recordedMode(manager) {
    return manager.getBranch().findLast(entry => entry.type === "mode_change")?.mode;
  }
  const supportsPrecise = session => typeof session?.getPreciseModeState === "function" &&
    typeof session.setPreciseModeState === "function" && typeof session.sessionManager.appendModeChange === "function";
  const conflictingMode = session => session.getPlanModeState?.()?.enabled ||
    session.getVibeModeState?.()?.enabled || session.getGoalModeState?.()?.enabled;
  let restoreMode = true;
  let accountEpoch = 0;
  function restorePrecise(ctx, session, launchDefault = false) {
    if (!restoreMode || !supportsPrecise(session)) return;
    restoreMode = false;
    // Even a new session has model and thinking entries before its first turn.
    // Only a recorded mode overrides the launch choice. Tree switches don't
    // inherit that choice when revisiting a branch without a mode change.
    const mode = recordedMode(ctx.sessionManager);
    const enabled = mode === "precise" || (mode === undefined && launchDefault);
    session.setPreciseModeState(enabled && !conflictingMode(session) ? { enabled: true } : undefined);
  }

  let compaction;
  let pendingGeneration = 0;
  const canCancelCompaction = session => typeof session?.getPendingColdCompaction === "function" &&
    typeof session.cancelPendingColdCompaction === "function";
  function setCompaction(ctx, pending, cancellable) {
    let next;
    if (pending) {
      const label = pending.reason === "model-switch" ? "Compaction on next prompt" : "Compaction on resume";
      const budget = pending.targetTokens == null
        ? `${pending.contextTokens} / ${pending.thresholdTokens}`
        : `${pending.contextTokens} → ${pending.targetTokens}`;
      next = `${label}: ${pending.method} · ${budget}${cancellable ? " · /compact-cancel" : ""}`;
    }
    if (next === compaction) return;
    compaction = next;
    ctx.ui.setStatus("psess-compaction", next);
  }
  function refreshCompaction(ctx, session) {
    const generation = ++pendingGeneration;
    const update = () => setCompaction(ctx, session?.getPendingColdCompaction?.(), canCancelCompaction(session));
    update();
    // The access check can change which method is eligible. A later model
    // selection or a new turn owns the status by the time it completes.
    session?.spotlightAccessProbe?.()?.then(() => {
      if (generation === pendingGeneration) update();
    }, () => {});
  }
  function clearCompaction(_event, ctx) {
    if (!ctx.hasUI || ctx.agent.kind !== "main") return;
    ++pendingGeneration;
    setCompaction(ctx);
  }

  // OMP 19.5/19.6 expose job snapshots, not a watchdog switch. This is
  // observational only: never interrupt a wait, spawn a turn or kill work.
  const quietMs = 5 * 60_000;
  const activity = new Map();
  let watchdog = false;
  let watchedSession;
  let lastQuiet;
  let nextCheck = 0;
  function quietJobs(ctx, running) {
    if ((!watchdog || !running?.length) && !lastQuiet && !activity.size) return;
    const now = Date.now();
    if (now < nextCheck && running?.length) return;
    nextCheck = now + 10_000;
    const ids = new Set();
    const quiet = [];
    const session = ownedSession(ctx);
    for (const job of watchdog ? running ?? [] : []) {
      if (job.status !== "running") continue;
      const key = identity(job);
      ids.add(key);
      const last = activity.get(key);
      const percent = job.completionPercent;
      let at = last && last.percent !== percent ? now : last?.at ?? job.startTime;
      if (job.type === "task" && job.agentId) {
        const ref = omp.AgentRegistry?.global().get(job.agentId);
        if (ref?.lastActivity > at) at = ref.lastActivity;
      } else if (job.type === "bash" && now - at >= quietMs) {
        const modified = session?.inspectAsyncJob?.(job.id)?.outputModified;
        if (modified > at) at = modified;
      }
      activity.set(key, { at, percent });
      if (now - at >= quietMs) quiet.push(job.id);
    }
    for (const key of activity.keys()) if (!ids.has(key)) activity.delete(key);
    const message = quiet.length ? `Quiet for 5+ min: ${quiet.join(", ")}` : undefined;
    if (message === lastQuiet) return;
    lastQuiet = message;
    ctx.ui.setStatus("psess-watchdog", message);
  }

  // A relocation hold can keep the gate closed independently of /pause.
  // Report only the user pause as resumable, never a background-work wait.
  let userPaused = false;
  let pauseStatus;
  function showPause(ctx, running) {
    let next;
    if (userPaused && pauseGate.paused) {
      const session = ownedSession(ctx);
      const active = session?.isStreaming && !session.agent.isPaused;
      next = `New model and tool calls paused · /resume${active ? " · current turn still active" : ""}`;
      if (running?.length) next += ` · unfinished jobs: ${running.length}`;
    }
    if (pauseStatus === next) return;
    pauseStatus = next;
    ctx.ui.setStatus("psess-pause", next);
  }

  function sessionControls(ctx, session) {
    const settings = session?.settings ?? omp.settings;
    const preset = settings?.sessionModelPreset?.preset;
    refreshCompaction(ctx, session);
    return {
      ...(canPause ? { paused: userPaused && pauseGate.paused } : {}),
      ...(supportsPrecise(session) ? { precise_mode: !!session.getPreciseModeState()?.enabled } : {}),
      ...(supportsTextToolCalls(session) ? { text_tool_calls: textToolCalls.get(session) } : {}),
      ...(typeof ctx.sessionManager.getArtifactManager === "function" ? {
        pasteFiles: true,
        pasteAutoFileThreshold: settings && pasteThreshold?.get(settings),
      } : {}),
      ...(typeof ctx.getAsyncJobSnapshot === "function" ? { wait_watchdog: watchdog } : {}),
      ...(canCancelCompaction(session) ? { cancelCompaction: true } : {}),
      ...(typeof preset === "string" ? { preset } : {}),
      roles: settings?.getModelRoles?.(),
    };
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
    if (!ctx.hasUI || ctx.agent.kind !== "main") return;
    const snapshot = ctx.getAsyncJobSnapshot?.();
    if (userPaused) showPause(ctx, snapshot?.running);
    if (watchdog) quietJobs(ctx, snapshot?.running);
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
    if (!ctx.hasUI || ctx.agent.kind !== "main") return;
    if (timer) ctx.clearTimer(timer);
    ++accountEpoch;
    restoreMode = true;
    const sessionId = ctx.sessionManager.getSessionId();
    if (sessionId !== watchedSession) {
      watchedSession = sessionId;
      watchdog = initial.wait_watchdog === true;
    }
    activity.clear();
    nextCheck = 0;
    quietJobs(ctx);
    clearCompaction(_event, ctx);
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
    if (watchdog && event.partialResult) {
      activity.set(key, { at: Date.now() });
      if (lastQuiet) nextCheck = 0;
    }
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

  async function accountSnapshot(ctx, provider, sessionId, credentialId) {
    // A read for the model being restored is only consumed if the daemon
    // verifies that provider and session. A pin always requires the live model.
    const matchesProvider = () => provider === ctx.model?.provider ||
      (credentialId === undefined && provider === initial.resumeProvider);
    const storage = ctx.modelRegistry?.authStorage;
    const sessions = storage?.sessions;
    if (
      typeof provider !== "string" || typeof sessionId !== "string" ||
      !matchesProvider() || typeof sessions?.get !== "function" ||
      typeof sessions.pin !== "function" || typeof sessions.release !== "function" ||
      typeof storage?.oauth?.accounts !== "function" ||
      typeof storage?.credentials?.reload !== "function"
    ) {
      return { error: "This OMP runtime does not expose native OAuth account selection." };
    }
    try {
      await storage.credentials.reload();
      if (!matchesProvider() || ctx.sessionManager.getSessionId() !== sessionId) {
        return { error: "The current OMP provider or session changed." };
      }
      const accounts = storage.oauth.accounts(provider, sessionId);
      if (credentialId !== undefined) {
        if (!ctx.isIdle()) return { error: "Wait for the current OMP turn to end before changing accounts." };
        if (credentialId === null) {
          if (sessions.get(provider, sessionId)?.explicit === true) sessions.release(provider, sessionId);
        } else if (!accounts.some((account) => account.credentialId === credentialId) ||
                   !sessions.pin(provider, sessionId, credentialId)) {
          return { error: "The selected OAuth account is no longer available to pin." };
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
      return { result: {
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
      } };
    } catch {
      return { error: "OMP could not read or change this session's OAuth account." };
    }
  }

  const control = {
    description: "Passession internal session control",
    async handler(args, ctx) {
      const { requestId, provider, sessionId, credentialId, cancelToken, readUsage, taskSnapshot, cancelTasks,
        control, enabled, pause, cancelCompaction, pasteRoot } = JSON.parse(
        Buffer.from(args, "base64url").toString("utf8"),
      );
      if (typeof requestId !== "string") return;
      let controls;
      const reply = (result) =>
        ctx.ui.notify("PSESS_COMMAND_RESULT " + JSON.stringify({ requestId, result, controls }), "info");
      const fail = (error) =>
        ctx.ui.notify("PSESS_COMMAND_RESULT " + JSON.stringify({ requestId, ok: false, error }), "info");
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
      if (ctx.agent.kind !== "main" || !sessionId || ctx.sessionManager.getSessionId() !== sessionId) {
        return fail("The current OMP session changed.");
      }
      // Extension commands run even during a stream. Never wait for idle:
      // the active turn itself may be parked here waiting for /resume.
      if (pause !== undefined) {
        if (!canPause || typeof pause !== "boolean") return fail("This OMP session cannot pause.");
        const changed = pause ? pauseGate.pause() : pauseGate.resume() !== undefined;
        userPaused = pause && pauseGate.paused;
        showPause(ctx, userPaused ? ctx.getAsyncJobSnapshot?.()?.running : undefined);
        return reply({ paused: userPaused, changed, held: !pause && pauseGate.paused });
      }
      if (pasteRoot === true) {
        // Ask at delivery, not startup: OMP can move a session's artifacts,
        // and temporary sessions and long Windows paths use a different root.
        const root = ctx.sessionManager.getArtifactManager?.()?.dir;
        return root ? reply(root) : fail("OMP cannot locate this session's local:// store.");
      }
      const session = ownedSession(ctx);
      restorePrecise(ctx, session);
      if (cancelCompaction === true) {
        if (!canCancelCompaction(session)) return fail("OMP cannot cancel a queued compaction.");
        if (!ctx.isIdle() || session.isCompacting) return fail("Wait for the current OMP turn to end.");
        // Cancelling a switch which owes no pass would also clear OMP's model-switch tracking.
        const cancelled = !!session.getPendingColdCompaction() && session.cancelPendingColdCompaction();
        refreshCompaction(ctx, session);
        return reply(cancelled);
      }
      if (control !== undefined) {
        if (typeof enabled !== "boolean" || !ctx.isIdle() || session?.isCompacting) {
          return fail("Wait for the current OMP turn to end before changing session settings.");
        }
        if (control === "precise_mode" && supportsPrecise(session)) {
          if (enabled && (conflictingMode(session) ||
              ["plan", "plan_paused", "goal", "goal_paused", "vibe"].includes(recordedMode(ctx.sessionManager)))) {
            return fail("Exit plan, vibe or goal mode before enabling Precise.");
          }
          if (!!session.getPreciseModeState()?.enabled !== enabled) {
            ctx.sessionManager.appendModeChange(enabled ? "precise" : "none");
            session.setPreciseModeState(enabled ? { enabled: true } : undefined);
          }
        } else if (control === "text_tool_calls" && supportsTextToolCalls(session)) {
          textToolCalls.override(session, enabled);
        } else if (control === "wait_watchdog" && typeof ctx.getAsyncJobSnapshot === "function") {
          watchdog = enabled;
          nextCheck = 0;
          activity.clear();
          quietJobs(ctx, ctx.getAsyncJobSnapshot()?.running);
        } else {
          return fail("This OMP session does not support that setting.");
        }
        controls = sessionControls(ctx, session);
        return reply(true);
      }
      controls = sessionControls(ctx, session);
      ++accountEpoch;
      const { result, error } = await accountSnapshot(ctx, provider, sessionId, credentialId);
      if (error && credentialId !== undefined) return fail(error);
      reply(result ?? null);
    },
  };
  // The RPC runner binds the real UI (or a no-op context for headless hosts)
  // before session_start. Do not advertise a command that cannot reply.
  pi.on("session_start", (_event, ctx) => {
    if (!ctx.hasUI || ctx.agent.kind !== "main") return;
    pi.registerCommand(command, control);
    watchChildren(ctx);
    watch(_event, ctx);
    const session = ownedSession(ctx);
    restorePrecise(ctx, session, initial.precise_mode === true);
    const sessionId = ctx.sessionManager.getSessionId();
    const provider = initial.resumeProvider ?? ctx.model?.provider;
    // Registration and prompt-affecting controls are synchronous. Never submit
    // a hidden slash prompt or hold up session_start for credential I/O.
    const announce = data => ctx.ui.notify("PSESS_COMMAND_RESULT " + JSON.stringify({
      requestId: command, sessionId, provider, ...data,
    }), "info");
    announce({ controls: sessionControls(ctx, session) });
    const epoch = accountEpoch;
    void accountSnapshot(ctx, provider, sessionId).then(({ result }) => {
      if (epoch === accountEpoch) announce({ result: result ?? null });
    });
  });
  pi.on("session_switch", watch);
  pi.on("session_branch", watch);
  pi.on("session_tree", watch);
  pi.on("auto_compaction_start", clearCompaction);
  pi.on("session_compact", clearCompaction);
  pi.on("agent_start", clearCompaction);
  pi.on("session_shutdown", () => {
    if (userPaused) pauseGate.resume();
    ++accountEpoch;
    ++pendingGeneration;
    unsubscribeChildren?.();
    unsubscribeChildren = undefined;
  });
  pi.on("before_agent_start", (event, ctx) => {
    if (ctx.agent.kind !== "main" || !ctx.hasUI) return;
    restorePrecise(ctx, ownedSession(ctx));
    // Advertise only the passive Markdown formats this client can render.
    return { systemPrompt: [...event.systemPrompt,
      "PSESS renders Markdown, path:line references, and fenced diff or patch blocks with an optional file path. " +
      "When useful, put :::name Title and ::: on separate lines around a note, tip, important, warning, caution, " +
      "insight, details, steps, tree or stats block. Use Markdown lists for steps, tree and stats (value · label or " +
      "before → after · label). Wrap explicitly closed :::tab, :::column or :::card blocks in ::::tabs, ::::columns " +
      "or ::::cards respectively, ending with :::: on its own line. Prefer ordinary prose for short answers."] };
  });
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
