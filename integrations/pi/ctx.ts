// ctx for pi: each bash call runs in the session's ctx tab (`ctx hook pi` decides how).
//
// At session start it asks ctx for the session's tab and puts its number in CTX_PARENT_TAB, so a
// pi that this one spawns (pi's subagent extension runs `pi -p` children) hangs its tabs under it.
// A pi with no screen of its own (`-p`, `--mode json`) gets a tab showing its transcript; when it
// saves no session (`--no-session`) this plugin records it where ctx-chat-sessions reads it.
import { execFileSync } from "node:child_process";
import { appendFileSync, mkdirSync } from "node:fs";
import { dirname } from "node:path";

const CTX = "ctx";

function hook(input: Record<string, unknown>): any {
  try {
    const reply = execFileSync(CTX, ["hook", "pi"], { input: JSON.stringify(input), encoding: "utf8", timeout: 10_000 });
    return JSON.parse(reply);
  } catch {
    return {}; // ctx isn't reachable: pi runs as it would have.
  }
}

export default function (pi: any) {
  let recordTo: string | undefined;
  let headless = false;

  const record = (line: Record<string, unknown>) => {
    if (!recordTo) return;
    try {
      appendFileSync(recordTo, JSON.stringify(line) + "\n");
    } catch {
      recordTo = undefined;
    }
  };

  pi.on("session_start", (_event: any, ctx: any) => {
    headless = ctx.mode !== "tui" && ctx.mode !== "rpc";
    const sessionId = ctx.sessionManager?.getSessionId?.() ?? "";
    const persisted = Boolean(ctx.sessionManager?.getSessionFile?.());
    const reply = hook({ event: "start", session_id: sessionId, cwd: ctx.cwd, headless, persisted });
    if (typeof reply.parent_tab === "number") process.env.CTX_PARENT_TAB = String(reply.parent_tab);
    if (typeof reply.record_to === "string") {
      recordTo = reply.record_to;
      try {
        mkdirSync(dirname(recordTo), { recursive: true });
        // pi's own format, so ctx-chat-sessions reads it like any pi session.
        record({ type: "session", version: 3, id: sessionId, timestamp: new Date().toISOString(), cwd: ctx.cwd });
        const model = ctx.model;
        if (model?.id) record({ type: "model_change", timestamp: new Date().toISOString(), provider: model.provider, modelId: model.id });
      } catch {
        recordTo = undefined;
      }
    }
  });

  pi.on("message_end", (event: any) => {
    record({ type: "message", timestamp: new Date().toISOString(), message: event.message });
  });

  // ctx-chat-sessions, if it's installed, saves what's new when a turn or the session ends.
  pi.on("agent_end", () => {
    hook({ event: "turn_end" });
  });

  pi.on("session_shutdown", (_event: any, ctx: any) => {
    hook({ event: "end", session_id: ctx.sessionManager?.getSessionId?.() ?? "", headless });
  });

  pi.on("tool_call", (event: any, ctx: any) => {
    if (event.toolName !== "bash" || typeof event.input?.command !== "string") return;
    const reply = hook({
      session_id: ctx.sessionManager?.getSessionId?.() ?? "",
      cwd: ctx.cwd,
      command: event.input.command,
      timeout_ms: typeof event.input.timeout === "number" ? event.input.timeout * 1000 : undefined,
      headless,
    });
    if (typeof reply.command === "string") event.input.command = reply.command;
  });
}
