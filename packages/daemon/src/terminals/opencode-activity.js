const V1_STATUS_EVENTS = {
  busy: "session.status.busy",
  retry: "session.status.retry",
  idle: "session.status.idle",
};

const V2_EVENTS = {
  "session.execution.started": "session.status.busy",
  "session.execution.succeeded": "session.status.idle",
  "session.execution.failed": "session.status.idle",
  "session.execution.interrupted": "session.status.idle",
  "permission.asked": "permission.asked",
  "permission.replied": "permission.replied",
};

function psessEventForV1(event) {
  const type = event.type;
  if (type === "permission.asked") return "permission.asked";
  if (type === "permission.replied") return "permission.replied";
  if (type !== "session.status") return null;
  return V1_STATUS_EVENTS[event.properties.status.type] ?? null;
}

let pendingHook = Promise.resolve();

function runPsessHook(event) {
  if (!process.env.PSESS_TERMINAL_ID) return;
  pendingHook = pendingHook.then(async () => {
    try {
      const child = Bun.spawn(["psess", "hooks", "opencode", event], {
        stdin: "ignore",
        stdout: "ignore",
        stderr: "ignore",
      });
      await child.exited;
    } catch {
      // A failed hook must not stall the events queued behind it.
    }
    return undefined;
  });
  return pendingHook;
}

export default {
  id: "psess-terminal-activity",
  server() {
    return {
      event: async ({ event }) => {
        const psessEvent = psessEventForV1(event);
        if (psessEvent) await runPsessHook(psessEvent);
      },
    };
  },
  setup(ctx) {
    const controller = new AbortController();
    void (async () => {
      for await (const event of ctx.event.subscribe({ signal: controller.signal })) {
        const psessEvent = V2_EVENTS[event.type];
        if (psessEvent) await runPsessHook(psessEvent);
      }
    })().catch(() => {});
    return () => controller.abort();
  },
};
