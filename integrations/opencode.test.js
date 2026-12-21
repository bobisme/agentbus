// Drives the TUI plugin against a fake OpenCode store and captures what it
// would send to agentbus. Run with `bun test integrations/`.
import { test, expect, mock, beforeEach } from "bun:test";

const sent = [];
mock.module("node:child_process", () => ({
  spawn: (_bin, args) => {
    const call = { args, stdin: "" };
    sent.push(call);
    return {
      on() {},
      unref() {},
      stdin: { on() {}, end: (t) => (call.stdin = t) },
    };
  },
}));
let effects = [];
mock.module("solid-js", () => ({ createEffect: (f) => effects.push(f) }));
mock.module("@opencode/plugin/tui", () => ({ Plugin: { define: (p) => p } }));

const plugin = (await import("./opencode.js")).default;

function fixture() {
  const now = Date.now();
  const sessions = {
    root: {
      id: "root", title: "Tern features", agent: "build",
      model: { id: "opus", providerID: "claude-agent", variant: "medium" },
      tokens: { output: 1000, reasoning: 500 },
      location: { directory: "/w/herd" }, time: { created: now - 9e5, updated: now },
    },
    kid: {
      id: "kid", parentID: "root", title: "Port the parser", agent: "general",
      model: { id: "gpt-6.2-sol", providerID: "openai", variant: "default" },
      time: { created: now - 6e4, updated: now },
    },
    old: {
      id: "old", parentID: "root", title: "Long finished", agent: "explore",
      model: { id: "opus", providerID: "claude-agent" }, time: { created: now - 9e6, updated: now - 8e6 },
    },
  };
  const tool = (name, status, files) => ({
    type: "tool", name, state: { status, metadata: files ? { files } : {} },
  });
  const messages = [
    // Newest first, as the API returns them: the plugin must sort.
    { type: "assistant", time: { created: now - 1e4, completed: now - 9e3 },
      tokens: { input: 2, cache: { read: 160000, write: 300 } },
      content: [tool("edit", "completed", [{ file: "src/a.rs", additions: 3, deletions: 1 }]), tool("shell", "running")] },
    { type: "assistant", time: { created: now - 2e4, completed: now - 1.9e4 },
      content: [tool("shell", "error"), tool("edit", "completed", [{ file: "src/a.rs", additions: 1, deletions: 0 }]),
        { type: "tool", name: "write", state: { status: "completed", input: { path: "/w/herd/new.rs", content: "secret" }, metadata: { truncated: false } } }] },
    { type: "user", time: { created: now - 3e4 } },
    { type: "assistant", time: { created: now - 4e4 }, content: [tool("write", "completed", [{ file: "/w/herd/old.rs" }])] },
  ];
  const kidMessages = [
    { type: "user", time: { created: now - 5e4 } },
    { type: "assistant", time: { created: now - 4e4, completed: now - 3.9e4 },
      content: [tool("edit", "completed", [{ file: "/w/herd/src/parser.rs", additions: 7, deletions: 2 }]),
                tool("shell", "error"), tool("shell", "error")] },
  ];
  const lists = { root: messages, kid: kidMessages };
  const synced = [];
  return {
    synced,
    data: {
      listen: () => () => {},
      location: {
        default: () => ({ directory: "/w/herd" }),
        model: {
          sync: async () => {},
          list: () => [{ id: "opus", providerID: "claude-agent", limit: { context: 432000, output: 0 } }],
        },
      },
      session: {
        get: (id) => sessions[id],
        root: () => "root",
        family: () => ["root", "kid", "old", "unloaded"],
        status: (id) => (id === "root" || id === "kid" ? "running" : "idle"),
        sync: async () => {},
        message: { list: (id) => lists[id] ?? [], sync: async (id) => synced.push(id) },
        permission: { list: () => [] },
        form: { list: () => [] },
      },
    },
    route: { type: "session", sessionID: "root" },
  };
}

function start(f) {
  effects = [];
  const ui = { router: { current: () => f.route }, slot: ({ render }) => (render(), () => {}) };
  return plugin.setup({ data: f.data, ui, location: undefined });
}

const flush = () => new Promise((r) => setTimeout(r, 1700));

beforeEach(() => (sent.length = 0));

test("reports state at once and a summary after the debounce", async () => {
  const f = fixture();
  const stop = start(f);
  effects.forEach((e) => e());
  expect(sent[0].args).toEqual(["hook", "state", "working", ""]);
  await flush();
  const summary = sent.find((c) => c.args[1] === "opencode");
  expect(summary).toBeDefined();
  const r = JSON.parse(summary.stdin);
  expect(r.title).toBe("Tern features");
  expect([r.model, r.effort]).toEqual(["opus", "medium"]);
  expect(r.tokens).toEqual({ output: 1500, context: 160302, context_limit: 432000 });
  // Only this turn: the write before the user message is not counted.
  expect([r.work.ok, r.work.failed, r.tools, r.last_tool]).toEqual([3, 1, 5, "shell"]);
  expect(r.work.failures[0].tool).toBe("shell");
  expect(r.work.files).toEqual([
    { path: "/w/herd/src/a.rs", added: 4, removed: 1, edits: 2, at: expect.any(Number) },
    // A write names its file but not how much changed.
    { path: "/w/herd/new.rs", added: null, removed: null, edits: 1, at: expect.any(Number) },
  ]);
  expect(summary.stdin).not.toContain("secret");
  // The running child, not the long-finished one or the one not yet loaded.
  expect(r.subagents.map((c) => [c.id, c.state, c.agent_type, c.effort])).toEqual([["kid", "working", "general", ""]]);
  // Started when given its current instructions, not when its session was made.
  expect(r.subagents[0].started).toBe(Math.floor(f.data.session.message.list("kid")[0].time.created / 1000));
  // Its own calls, from its own session, in a report of its own, and not
  // also in the parent's.
  expect(r.subagents[0].work).toBeUndefined();
  const kidCall = sent.find((c) => c.args[1] === "opencode-child");
  expect(sent.indexOf(kidCall)).toBeGreaterThan(sent.indexOf(summary));
  const kid = JSON.parse(kidCall.stdin);
  expect(kid.id).toBe("kid");
  expect([kid.tools, kid.last_tool, kid.work.ok, kid.work.failed, kid.work.failure_streak]).toEqual([3, "shell", 1, 2, 2]);
  expect(kid.work.files.map((x) => [x.path, x.added, x.removed])).toEqual([["/w/herd/src/parser.rs", 7, 2]]);
  expect(r.work.files.some((x) => x.path.endsWith("parser.rs"))).toBe(false);
  // The running child's messages were asked for.
  expect(f.synced).toContain("kid");
  expect(summary.stdin.length).toBeLessThan(3300);
  stop();
});

test("sends nothing new when nothing changed", async () => {
  const f = fixture();
  const stop = start(f);
  effects.forEach((e) => e());
  await flush();
  const n = sent.filter((c) => c.args[1] === "opencode").length;
  effects.forEach((e) => e());
  await flush();
  expect(sent.filter((c) => c.args[1] === "opencode").length).toBe(n);
  stop();
});

test("the home screen clears the pane's details", async () => {
  const f = fixture();
  f.route = { type: "home" };
  const stop = start(f);
  effects.forEach((e) => e());
  await flush();
  const r = JSON.parse(sent.find((c) => c.args[1] === "opencode").stdin);
  expect(r).toEqual({ title: "", subagents: [], work: null });
  stop();
});

test("a huge turn is trimmed to fit, and says so", async () => {
  const f = fixture();
  const many = Array.from({ length: 200 }, (_, i) => ({ file: `src/deep/path/number/${i}/file.rs`, additions: 1, deletions: 1 }));
  const list = f.data.session.message.list("root");
  list[0].content.push({ type: "tool", name: "apply_patch", state: { status: "completed", metadata: { files: many } } });
  const stop = start(f);
  effects.forEach((e) => e());
  await flush();
  const c = sent.find((x) => x.args[1] === "opencode");
  const r = JSON.parse(c.stdin);
  expect(c.stdin.length).toBeLessThanOrEqual(3300);
  expect(r.work.files_truncated).toBe(true);
  expect(r.work.files.length).toBeGreaterThan(0);
  stop();
});

test("a finished subagent reports its last answer, and how it ended", async () => {
  const f = fixture();
  f.data.session.status = (id) => (id === "root" ? "running" : "idle");
  f.data.session.get("kid").outcome = "interrupted";
  f.data.session.message.list("kid").push({
    type: "assistant", time: { created: Date.now() - 1000 },
    content: [{ type: "text", text: "Parser ported;\n  two tests\tstill fail." }],
  });
  const stop = start(f);
  effects.forEach((e) => e());
  await flush();
  const r = JSON.parse(sent.find((x) => x.args[1] === "opencode").stdin);
  expect(r.subagents[0].state).toBe("done");
  expect(r.subagents[0].result).toBeUndefined();
  const kid = JSON.parse(sent.find((x) => x.args[1] === "opencode-child").stdin);
  expect(kid.result).toBe("interrupted: Parser ported; two tests still fail.");
  stop();
});

test("an answer from before a follow-up is not the result", async () => {
  const f = fixture();
  f.data.session.status = (id) => (id === "root" ? "running" : "idle");
  const list = f.data.session.message.list("kid");
  list.push({ type: "assistant", time: { created: Date.now() - 3000 }, content: [{ type: "text", text: "old answer" }] });
  list.push({ type: "user", time: { created: Date.now() - 2000 } });
  list.push({ type: "assistant", time: { created: Date.now() - 1000 }, content: [{ type: "tool", name: "shell", state: { status: "completed" } }] });
  const stop = start(f);
  effects.forEach((e) => e());
  await flush();
  const kid = JSON.parse(sent.find((x) => x.args[1] === "opencode-child").stdin);
  expect(kid.result).toBe("");
  stop();
});

test("an idle family dates from when its last member stopped", async () => {
  const f = fixture();
  const summary = async () => {
    sent.length = 0;
    const stop = start(f);
    effects.forEach((e) => e());
    await flush();
    stop();
    return JSON.parse(sent.find((x) => x.args[1] === "opencode").stdin);
  };
  f.data.session.get("root").time.idle = 5_000_000;
  f.data.session.get("kid").time.idle = 9_000_000;
  expect((await summary()).idle_since).toBe(0);
  f.data.session.status = () => "idle";
  expect((await summary()).idle_since).toBe(9000);
});

test("a running subagent has no result yet", async () => {
  const f = fixture();
  f.data.session.message.list("kid").push({
    type: "assistant", time: { created: Date.now() - 1000 }, content: [{ type: "text", text: "halfway" }],
  });
  const stop = start(f);
  effects.forEach((e) => e());
  await flush();
  const kid = JSON.parse(sent.find((x) => x.args[1] === "opencode-child").stdin);
  expect(kid.result).toBe("");
  stop();
});

test("a subagent whose messages are not loaded reports no work", async () => {
  const f = fixture();
  const list = f.data.session.message.list("root");
  f.data.session.message.list = (id) => (id === "root" ? list : []);
  const stop = start(f);
  effects.forEach((e) => e());
  await flush();
  expect(sent.some((x) => x.args[1] === "opencode-child")).toBe(false);
  stop();
});

test("each report fits on its own, however large the family", async () => {
  const f = fixture();
  const many = Array.from({ length: 60 }, (_, i) => ({ file: "src/kid/deep/path/" + i + ".rs", additions: 1, deletions: 1 }));
  f.data.session.message.list("kid")[1].content.push({ type: "tool", name: "apply_patch", state: { status: "completed", metadata: { files: many } } });
  const big = Array.from({ length: 30 }, (_, i) => ({ file: "src/parent/somewhat/long/path/" + i + ".rs", additions: 1, deletions: 1 }));
  f.data.session.message.list("root")[0].content.push({ type: "tool", name: "apply_patch", state: { status: "completed", metadata: { files: big } } });
  const stop = start(f);
  effects.forEach((e) => e());
  await flush();
  const c = sent.find((x) => x.args[1] === "opencode");
  const r = JSON.parse(c.stdin);
  expect(c.stdin.length).toBeLessThanOrEqual(3300);
  expect(r.work.files.length).toBeGreaterThan(0);
  const k = sent.find((x) => x.args[1] === "opencode-child");
  expect(k.stdin.length).toBeLessThanOrEqual(3300);
  const kid = JSON.parse(k.stdin);
  // 60 files cut to the 24 listed, then halved only if still too large.
  expect(kid.work.files.length).toBeGreaterThan(5);
  expect(kid.work.files_truncated).toBe(true);
  stop();
});

test("no user message in view means the turn is unknown", async () => {
  const f = fixture();
  const list = f.data.session.message.list("root").filter((m) => m.type !== "user");
  f.data.session.message.list = (id) => (id === "root" ? list : []);
  const stop = start(f);
  effects.forEach((e) => e());
  await flush();
  const r = JSON.parse(sent.find((x) => x.args[1] === "opencode").stdin);
  expect(r.work).toBeNull();
  expect(r.tokens.context).toBe(160302);
  stop();
});
