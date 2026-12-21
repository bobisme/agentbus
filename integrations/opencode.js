// OpenCode 2 reporter. Run in the TUI: the shared server doesn't own the pane.
//
// Two reports. `hook state` is immediate and tiny: working, blocked or idle.
// `hook opencode` is a summary of the session family on screen — identity,
// tokens, the context window OpenCode states for the model, this turn's tool
// outcomes and edits, and child sessions (OpenCode's subagents). It is
// debounced, sent only when it changes, and kept under agentbus's 4 KB atomic
// limit. Only names, paths and counts are sent: no prompts, tool input or
// output, or file contents.
import { spawn } from "node:child_process";
import { Plugin } from "@opencode/plugin/tui";
import { createEffect } from "solid-js";

const agentbus = process.env.AGENTBUS_BIN || `${process.env.HOME}/.local/bin/agentbus`;
const DEBOUNCE_MS = 1500;
const MAX_BYTES = 3300;
const MAX_FILES = 24;
// How often a running subagent's messages are fetched again. The TUI only
// keeps the session on screen current by itself.
const CHILD_RESYNC_MS = 10 * 1000;
const MAX_CHILDREN = 12;
// Finished children stay listed this long after they last changed.
const CHILD_RECENT_MS = 30 * 60 * 1000;
// Tools that change the file named by their `path` input.
const FILE_TOOLS = new Set(["write", "edit"]);

function run(args, stdin) {
  try {
    // Never read the TUI's keystrokes or wait on the observer.
    const child = spawn(agentbus, args, { stdio: [stdin === undefined ? "ignore" : "pipe", "ignore", "ignore"] });
    child.on("error", () => {});
    if (stdin !== undefined) {
      child.stdin.on("error", () => {});
      child.stdin.end(stdin);
    }
    child.unref();
  } catch {
    // A missing reporter must not interrupt OpenCode.
  }
}

const secs = (ms) => (typeof ms === "number" && ms > 0 ? Math.floor(ms / 1000) : 0);
const cut = (t, n) => {
  const s = String(t ?? "").replace(/[\u0000-\u001f\u007f-\u009f]/g, " ").trim();
  return s.length > n ? s.slice(0, n - 1) + "…" : s;
};
const effortOf = (model) => (model?.variant && model.variant !== "default" ? model.variant : "");

// The window OpenCode itself states for this model, or nothing. Never guessed.
function limitOf(data, location, model) {
  if (!model) return undefined;
  const models = data.location?.model?.list?.(location) ?? [];
  const m = models.find((x) => x.id === model.id && x.providerID === model.providerID);
  const l = m?.limit?.context;
  return typeof l === "number" && l > 0 ? l : undefined;
}

// What the current turn's tool calls did: everything after the last user
// message. Unknown (null) when no user message is loaded, since then the turn's
// start is not in view and a partial count would read as the whole turn.
function turnOf(messages, dir, maxFiles = MAX_FILES) {
  const sorted = [...messages].sort((a, b) => (a.time?.created ?? 0) - (b.time?.created ?? 0));
  let start = -1;
  sorted.forEach((m, i) => {
    if (m.type === "user") start = i;
  });
  const abs = (p) => (!p || p.startsWith("/") || !dir ? p : `${dir.replace(/\/$/, "")}/${p}`);
  let context = 0;
  for (const m of sorted) {
    const t = m.tokens;
    if (m.type === "assistant" && t) {
      const c = (t.input ?? 0) + (t.cache?.read ?? 0) + (t.cache?.write ?? 0);
      if (c > 0) context = c;
    }
  }
  if (start < 0) return { context, tools: 0, last_tool: "", turn_started: 0, work: null };
  const work = { ok: 0, failed: 0, failure_streak: 0, failures: [], files: [], files_truncated: false, progress_at: 0 };
  const files = new Map();
  let tools = 0;
  let last = "";
  for (const m of sorted.slice(start + 1)) {
    if (m.type !== "assistant") continue;
    const at = secs(m.time?.completed ?? m.time?.streamed ?? m.time?.created);
    for (const part of m.content ?? []) {
      if (part?.type !== "tool") continue;
      const name = cut(part.name ?? part.tool ?? "", 40);
      tools++;
      last = name;
      const status = part.state?.status;
      if (status === "completed") {
        work.ok++;
        work.failure_streak = 0;
        work.progress_at = Math.max(work.progress_at, at);
        // `edit` says which files and by how much. `write` says only the path
        // it was given, so that file is listed with its counts unknown.
        let changed = part.state?.metadata?.files;
        if (!Array.isArray(changed) && FILE_TOOLS.has(name) && typeof part.state?.input?.path === "string") {
          changed = [{ file: part.state.input.path }];
        }
        for (const f of changed ?? []) {
          const path = abs(f?.file ?? f?.path);
          if (!path) continue;
          const prev = files.get(path);
          const add = typeof f.additions === "number" ? f.additions : null;
          const del = typeof f.deletions === "number" ? f.deletions : null;
          files.set(path, {
            path,
            added: prev ? (prev.added === null || add === null ? null : prev.added + add) : add,
            removed: prev ? (prev.removed === null || del === null ? null : prev.removed + del) : del,
            edits: (prev?.edits ?? 0) + 1,
            at: Math.max(prev?.at ?? 0, at),
          });
        }
      } else if (status === "error") {
        work.failed++;
        work.failure_streak++;
        work.progress_at = Math.max(work.progress_at, at);
        work.failures.push({ tool: name, at });
        if (work.failures.length > 5) work.failures.shift();
      }
    }
  }
  work.files = [...files.values()].sort((a, b) => b.at - a.at);
  if (work.files.length > maxFiles) {
    work.files = work.files.slice(0, maxFiles);
    work.files_truncated = true;
  }
  const userAt = secs(sorted[start].time?.created);
  return { context, tools, last_tool: last, turn_started: userAt, work };
}

// A finished subagent's answer: its last assistant text, on one line, marked
// when the session did not succeed. Model output only, never a prompt.
function resultOf(info, messages) {
  const sorted = [...messages].sort((a, b) => (b.time?.created ?? 0) - (a.time?.created ?? 0));
  let text = "";
  for (const m of sorted) {
    // An answer from before its latest instructions is not its answer now.
    if (m.type === "user") break;
    if (m.type !== "assistant") continue;
    text = (m.content ?? [])
      .filter((p) => p?.type === "text" && typeof p.text === "string")
      .map((p) => p.text)
      .join(" ");
    if (text.trim()) break;
  }
  text = cut(text.replace(/\s+/g, " "), 160);
  const outcome = info.outcome;
  if (outcome && outcome !== "succeeded") return text ? `${outcome}: ${text}` : outcome;
  return text;
}

function summarize(data, location, rootID, wanted, messages) {
  const session = data.session;
  const info = rootID ? session.get(rootID) : undefined;
  if (!info) {
    // Home screen, or not loaded yet: say nothing is known rather than keep
    // the previous session's details on this pane.
    return { title: "", subagents: [], work: null };
  }
  const dir = info.location?.directory ?? "";
  const turn = turnOf(session.message?.list?.(rootID) ?? [], dir);
  const now = Date.now();
  const children = [];
  // The family is idle from when its last member stopped.
  let idle = session.status(rootID) !== "running";
  let idleAt = info.time?.idle ?? 0;
  for (const id of session.family(rootID) ?? []) {
    if (id === rootID) continue;
    const c = session.get(id);
    if (!c) {
      wanted.add(id);
      continue;
    }
    const running = session.status(id) === "running";
    if (running) idle = false;
    idleAt = Math.max(idleAt, c.time?.idle ?? 0);
    const changed = c.time?.updated ?? c.time?.created ?? 0;
    if (!running && now - changed > CHILD_RECENT_MS) continue;
    messages.set(id, running);
    // Its own session's calls only, so nothing is counted against both it and
    // its parent. Unknown until its messages have been fetched.
    const own = session.message?.list?.(id) ?? [];
    const turn = own.length ? turnOf(own, c.location?.directory ?? dir) : undefined;
    children.push({
      id,
      agent_type: cut(c.agent ?? "subagent", 40),
      description: cut(c.title, 100),
      state: running ? "working" : "done",
      model: c.model?.id ?? "",
      effort: effortOf(c.model),
      // From its current instructions: a subagent given a follow-up days
      // later has been at this for minutes, not days.
      started: turn?.turn_started || secs(c.time?.created),
      ...(turn && { tools: turn.tools, last_tool: turn.last_tool }),
      ...(!running && own.length && { result: resultOf(c, own) }),
      ...(turn?.work && { work: turn.work }),
      changed,
    });
  }
  children.sort((a, b) => (a.state === b.state ? b.changed - a.changed : a.state === "working" ? -1 : 1));
  const t = info.tokens ?? {};
  return {
    title: cut(info.title, 120),
    cwd: dir,
    model: info.model?.id ?? "",
    effort: effortOf(info.model),
    tokens: {
      output: (t.output ?? 0) + (t.reasoning ?? 0),
      context: turn.context,
      context_limit: limitOf(data, location, info.model),
    },
    tools: turn.tools,
    last_tool: turn.last_tool,
    turn_started: turn.turn_started,
    idle_since: idle ? secs(idleAt) : 0,
    work: turn.work,
    subagents: children.slice(0, MAX_CHILDREN).map(({ changed, ...c }) => c),
  };
}

// Each subagent's own work goes in a report of its own, so a large family does
// not crowd its parent's summary out of the atomic limit.
function split(report) {
  const own = [];
  for (const c of report.subagents ?? []) {
    if (c.tools !== undefined || c.result)
      own.push({ id: c.id, tools: c.tools ?? 0, last_tool: c.last_tool ?? "", work: c.work ?? null, result: c.result ?? "" });
    delete c.result;
    delete c.tools;
    delete c.last_tool;
    delete c.work;
  }
  return own;
}

// Shed detail until the report fits, least useful first: files, then
// subagents. A subagent's own report only ever has files to shed.
function fit(report) {
  let text = JSON.stringify(report);
  const w = report.work;
  while (text.length > MAX_BYTES && w && w.files.length > 0) {
    w.files = w.files.slice(0, Math.floor(w.files.length / 2));
    w.files_truncated = true;
    text = JSON.stringify(report);
  }
  while (text.length > MAX_BYTES && report.subagents?.length > 0) {
    report.subagents.pop();
    text = JSON.stringify(report);
  }
  return text.length > MAX_BYTES ? undefined : text;
}

export default Plugin.define({
  id: "agentbus",
  setup({ data, ui, location: own }) {
    // Guarded throughout: a setup that throws would also lose the state
    // report, which is the one thing every pane depends on.
    const location = own ?? data.location?.default?.();
    data.location?.model?.sync?.(location)?.catch?.(() => {});
    const requested = new Set();
    // Subagent id → when its messages were last fetched, and whether it was
    // still running then; a finished one is fetched once more, then left.
    const fetched = new Map();
    let timer;
    let lastSummary;
    // Subagent id → the last report sent for it.
    const lastChild = new Map();
    let rootID;

    const send = () => {
      timer = undefined;
      try {
        const wanted = new Set();
        const messages = new Map();
        const report = summarize(data, location, rootID, wanted, messages);
        const own = split(report);
        const text = fit(report);
        const now = Date.now();
        for (const [id, running] of messages) {
          const f = fetched.get(id);
          const due = !f || (running ? now - f.at > CHILD_RESYNC_MS : f.running);
          if (!due) continue;
          fetched.set(id, { at: now, running });
          data.session.message?.sync?.(id)?.then?.(schedule, () => {});
        }
        for (const id of wanted) {
          if (requested.has(id)) continue;
          requested.add(id);
          data.session.sync?.(id)?.then?.(schedule, () => {});
        }
        // The summary first, so a subagent is listed by the time its own
        // report lands (agentbus holds one that arrives early regardless).
        if (text !== undefined && text !== lastSummary) {
          lastSummary = text;
          run(["hook", "opencode"], text);
        }
        for (const r of own) {
          if (r.work === null && !r.result) continue;
          const t = fit(r);
          if (t === undefined || t === lastChild.get(r.id)) continue;
          lastChild.set(r.id, t);
          run(["hook", "opencode-child"], t);
        }
      } catch {
        // A reporting bug must never surface in the TUI.
      }
    };
    const schedule = () => {
      if (timer === undefined) timer = setTimeout(send, DEBOUNCE_MS);
    };
    // Any server event may change what the summary says; the debounce and the
    // equality check keep that to one cheap comparison per second at most.
    const stop = typeof data.listen === "function" ? data.listen(schedule) : undefined;

    // Observe the same reactive state as the UI. This also covers switching
    // tabs and attaching to a session already waiting for a reply.
    let last;
    const slot = ui.slot({
      append: "app",
      render() {
        createEffect(() => {
          const route = ui.router.current();
          const session = data.session;
          let state = "idle";
          let detail = "";
          let root;
          if (route.type === "session") {
            root = session.root(route.sessionID);
            for (const id of new Set([root, ...session.family(root)])) {
              if (session.permission.list(id)?.length) detail = "permission";
              else if (session.form.list(id)?.length) detail = "question";
              if (session.status(id) === "running") state = "working";
            }
            if (detail) state = "blocked";
          }
          if (root !== rootID) {
            rootID = root;
            fetched.clear();
            lastChild.clear();
            if (root) session.message?.sync?.(root)?.then?.(schedule, () => {});
            schedule();
          }
          const key = `${state}:${detail}`;
          if (key === last) return;
          last = key;
          run(["hook", "state", state, detail]);
          schedule();
        });
        return null;
      },
    });
    return () => {
      stop?.();
      if (timer !== undefined) clearTimeout(timer);
      if (typeof slot === "function") slot();
    };
  },
});
