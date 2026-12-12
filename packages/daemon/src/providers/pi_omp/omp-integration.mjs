// The RPC state exposes neither the running jobs nor explicit OAuth affinity.
const command = "__PASEO_ACCOUNT_COMMAND__";

export default function paseoOmp(pi) {
  // Keep native ids in this process. A recycled id must not inherit a Stop
  // action from an old run, even if the client missed the intervening removal.
  const jobs = new Map();
  let timer;
  const preview = (text) => text && text.length > 1024 ? text.slice(0, 1023) + "…" : text;
  function publish(ctx) {
    const running = ctx.getAsyncJobSnapshot()?.running ?? [];
    if (!running.length && !jobs.size) return;
    let changed = false;
    for (const job of running) {
      if (job.type === "task" || job.status !== "running") continue;
      const previous = jobs.get(job.id);
      const sameRun = previous?.startedAtMs === job.startTime && previous?.type === job.type;
      const description = preview(job.intent || job.label || job.command || job.type);
      const line = preview(job.command || (job.type === "bash" ? job.label : undefined));
      if (sameRun && previous.description === description && previous.command === line) {
        previous.seen = true;
        continue;
      }
      changed = true;
      jobs.set(job.id, {
        seen: true,
        token: sameRun ? previous.token : crypto.randomUUID(),
        type: job.type,
        description,
        command: line,
        startedAtMs: job.startTime,
      });
    }
    for (const [id, job] of jobs) {
      if (!job.seen) {
        jobs.delete(id);
        changed = true;
      }
      job.seen = undefined;
    }
    if (changed) ctx.ui.setStatus(command, JSON.stringify([...jobs.values()]));
  }

  function watch(_event, ctx) {
    if (!ctx.hasUI) return;
    if (timer) ctx.clearTimer(timer);
    if (jobs.size) {
      jobs.clear();
      ctx.ui.setStatus(command, "[]");
    }
    publish(ctx);
    // Async jobs can finish or be handed off outside any tool or agent turn.
    // OMP unrefs this timer and clears it on session_shutdown.
    timer = ctx.setInterval(() => publish(ctx), 500);
  }

  const control = {
    description: "Passession internal session control",
    async handler(args, ctx) {
      const { requestId, provider, sessionId, credentialId, cancelToken } = JSON.parse(
        Buffer.from(args, "base64url").toString("utf8"),
      );
      if (typeof requestId !== "string") return;
      const reply = (result) =>
        ctx.ui.notify("PASEO_COMMAND_RESULT " + JSON.stringify({ requestId, result }), "info");
      const fail = (error) =>
        ctx.ui.notify("PASEO_COMMAND_RESULT " + JSON.stringify({ requestId, ok: false, error }), "info");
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
        reply({
          explicit: pin?.type === "oauth" && pin.explicit === true ? pin.credentialId : null,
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
  pi.on("tool_execution_end", (_event, ctx) => {
    if (ctx.hasUI) publish(ctx);
  });
}
