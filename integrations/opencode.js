// OpenCode 2 reporter. Run in the TUI: the shared server doesn't own the pane.
import { spawn } from "node:child_process";
import { Plugin } from "@opencode/plugin/tui";
import { createEffect } from "solid-js";

const agentbus = process.env.AGENTBUS_BIN || `${process.env.HOME}/.local/bin/agentbus`;

function report(state, detail = "") {
  try {
    // Never read the TUI's keystrokes or wait on the observer.
    const child = spawn(agentbus, ["hook", "state", state, detail], { stdio: "ignore" });
    child.on("error", () => {});
    child.unref();
  } catch {
    // A missing reporter must not interrupt OpenCode.
  }
}

export default Plugin.define({
  id: "agentbus",
  setup({ data, ui }) {
    // Observe the same reactive state as the UI. This also covers switching
    // tabs and attaching to a session already waiting for a reply.
    let last;
    return ui.slot({
      append: "app",
      render() {
        createEffect(() => {
          const route = ui.router.current();
          const session = data.session;
          let state = "idle";
          let detail = "";
          if (route.type === "session") {
            const root = session.root(route.sessionID);
            for (const id of new Set([root, ...session.family(root)])) {
              if (session.permission.list(id)?.length) detail = "permission";
              else if (session.form.list(id)?.length) detail = "question";
              if (session.status(id) === "running") state = "working";
            }
            if (detail) state = "blocked";
          }
          const key = `${state}:${detail}`;
          if (key === last) return;
          last = key;
          report(state, detail);
        });
        return null;
      },
    });
  },
});
