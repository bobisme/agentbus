// agentbus reporter for pi (pi-coding-agent). Installed by `just sync-pi`.
//
// The session file is the primary source and agentbus reads it without any
// help. This tells it the three things that file cannot:
//
//   - where the session is running: its pid and pane, through `hook register`
//   - when pi is waiting on the user, through `hook state blocked`
//   - when a turn whose last attempt failed is over, through `hook turn-end`
//
// The last needs explaining. pi retries a failed request and persists every
// failed attempt, so an `error` in the file does not mean the turn ended.
// `agent_settled` is pi's one final boundary. It is reported for every turn,
// and agentbus acts on it only for a turn the file left open.
//
// Every call is fire-and-forget and swallows its errors: a monitoring hook
// must never be able to slow down or break the agent.

import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { spawn } from "node:child_process";

// Substituted at install time, as an absolute path, so it does not depend on
// pi's PATH.
const AGENTBUS = "__AGENTBUS__";

type Ctx = {
	sessionManager: { getSessionId(): string; getSessionFile(): string | undefined };
};

function report(args: string[], payload: Record<string, unknown>) {
	try {
		// No shell: the hook's parent process must be pi itself, because
		// agentbus walks up from its parent to record the agent's pid.
		const child = spawn(AGENTBUS, ["hook", ...args], {
			stdio: ["pipe", "ignore", "ignore"],
		});
		child.on("error", () => {});
		child.stdin?.on("error", () => {});
		child.stdin?.end(JSON.stringify(payload));
		child.unref();
	} catch {
		// Not installed, or not executable. Nothing to do.
	}
}

// An ephemeral session (`--no-session`) has no file, so agentbus cannot observe
// it, and a registration for it would describe nothing.
//
// No cwd or model: the session file's header and messages carry both, and a
// payload that names them is republished as identity on every report.
function session(ctx: Ctx) {
	const transcript = ctx.sessionManager.getSessionFile();
	if (!transcript) return undefined;
	return {
		session_id: ctx.sessionManager.getSessionId(),
		transcript_path: transcript,
	};
}

export default function agentbus(pi: ExtensionAPI) {
	const register = (_event: unknown, ctx: Ctx) => {
		const s = session(ctx);
		if (s) report(["register"], s);
	};

	// A new, resumed or forked session has a new id, and needs its own binding.
	pi.on("session_start", register);
	// Registered again on each prompt, as Claude and Codex do from
	// UserPromptSubmit, so a binding lost in an observer restart comes back
	// with the next prompt.
	pi.on("before_agent_start", register);

	pi.on("ui_prompt_start", (event, ctx) => {
		const s = session(ctx);
		if (s) report(["state", "blocked", event.kind ?? "prompt"], s);
	});

	pi.on("agent_settled", (_event, ctx) => {
		const s = session(ctx);
		if (s) report(["turn-end"], { ...s, source: "pi" });
	});
}
