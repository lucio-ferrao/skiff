// skiff for omp: what the Claude hooks of claude-plugin/hooks/hooks.json report, from omp's
// extension events (omp has no command hooks). Linked into ~/.omp/agent/extensions/.
// - the state of the session (skiff state): working while the agent runs, asking while a tool
//   waits for approval or the ask tool for an answer, ready when it ends, idle at start and exit;
// - its name (skiff title), when the user renames the conversation (not omp's generated titles);
// - the conversation's id, in the session's `omp` label, for skiff save and restore (zmx labels
//   take only [A-Za-z0-9._-], so not the session file's path).
// Outside a zmx session, and in an omp started from another omp's shell (OMPCODE=1), it does nothing.
// @ts-nocheck

import { spawn } from "node:child_process";
import path from "node:path";

const session = process.env.ZMX_SESSION;
const enabled = !!session && process.env.OMPCODE !== "1";

let queue = Promise.resolve();

/** Runs the commands one after another, so the states arrive in the order they happened. */
function run(command: string, args: string[]): void {
  queue = queue.then(
    () =>
      new Promise<void>((resolve) => {
        const child = spawn(command, args, { stdio: "ignore" });
        const timer = setTimeout(() => child.kill(), 5000);
        timer.unref?.();
        const done = () => {
          clearTimeout(timer);
          resolve();
        };
        child.on("error", done);
        child.on("exit", done);
      }),
  );
}

export default function (pi) {
  if (!enabled) {
    return;
  }

  let root = false;
  let active = false;
  let waiting = 0;
  let last: string | undefined;
  let unsubscribeName: (() => void) | undefined;
  let named: unknown;
  let recorded: string | undefined;

  function state(next: string) {
    if (next === last) return;
    last = next;
    run("skiff", ["state", next]);
  }

  function current() {
    return waiting > 0 ? "asking" : active ? "working" : "idle";
  }

  /** The conversation's id, for skiff save; omp has a file for it only after the first message. */
  function record(ctx) {
    try {
      const manager = ctx?.sessionManager;
      const file = manager?.getSessionFile?.();
      const id = manager?.getSessionId?.();
      const plain = typeof id === "string" && /^[A-Za-z0-9._-]+$/.test(id);
      if (typeof file === "string" && path.isAbsolute(file) && plain && id !== recorded) {
        recorded = id;
        run("zmx", ["set", session, `omp=${id}`]);
      }
    } catch {}
  }

  /** The conversation now open: its id, and its name for skiff title. */
  function follow(ctx) {
    record(ctx);
    const manager = ctx?.sessionManager;
    if (manager === named) return;
    named = manager;
    unsubscribeName?.();
    unsubscribeName = manager?.onSessionNameChanged?.(() => {
      const name = manager.getSessionName?.();
      if (manager.titleSource === "user" && typeof name === "string" && name) {
        run("skiff", ["title", name]);
      }
    });
  }

  /** Only the omp with a screen is the session's agent, not its subagents. */
  function start(ctx): boolean {
    if (ctx?.hasUI !== true) return false;
    root = true;
    follow(ctx);
    return true;
  }

  pi.on("session_start", (_event, ctx) => {
    if (!start(ctx)) return;
    active = ctx?.isIdle?.() === false;
    state(current());
  });

  pi.on("session_switch", (_event, ctx) => {
    if (!start(ctx)) return;
    active = false;
    waiting = 0;
    state("idle");
  });

  pi.on("agent_start", (_event, ctx) => {
    if (!root && !start(ctx)) return;
    record(ctx);
    active = true;
    state(current());
  });

  pi.on("tool_approval_requested", (_event, ctx) => {
    if (!root && !start(ctx)) return;
    waiting += 1;
    state(current());
  });

  pi.on("tool_approval_resolved", () => {
    if (!root) return;
    waiting = Math.max(0, waiting - 1);
    state(current());
  });

  pi.on("tool_execution_start", (event, ctx) => {
    if (event?.toolName !== "ask" || (!root && !start(ctx))) return;
    waiting += 1;
    state(current());
  });

  pi.on("tool_execution_end", (event) => {
    if (event?.toolName !== "ask" || !root) return;
    waiting = Math.max(0, waiting - 1);
    state(current());
  });

  pi.on("agent_end", (event, ctx) => {
    // a continuation already scheduled is not the end of the turn
    if (!root || !active || event?.willContinue === true) return;
    record(ctx);
    active = false;
    waiting = 0;
    state("ready");
  });

  pi.on("session_shutdown", () => {
    if (!root) return;
    unsubscribeName?.();
    state("idle");
  });
}
