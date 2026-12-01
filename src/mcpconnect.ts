// Settings > Claude: what to add to Claude Code or Claude Desktop so they can work on this project
// through Scribe's MCP server (`scribe --mcp`, src-tauri/src/mcp.rs). Scribe only copies the text;
// it never edits another app's configuration.
import { invoke } from "@tauri-apps/api/core";
import { $, baseName, root, setStatus } from "./core";

const WRITES = "scribe.mcpWrites";

function writesAllowed(): boolean {
  try { return localStorage.getItem(WRITES) !== "false"; } catch { return true; }
}

// A Windows path keeps its backslashes; a Unix shell needs ", \, $ and ` escaped inside quotes.
const windows = navigator.userAgent.includes("Windows");
const quote = (s: string) => (windows ? `"${s.replace(/"/g, '""')}"` : `"${s.replace(/(["\\$`])/g, "\\$1")}"`);

async function serverCommand(): Promise<{ command: string; args: string[] } | null> {
  if (!root) {
    setStatus("Open a project first: Claude works on one project at a time", "err");
    return null;
  }
  const command = await invoke<string>("app_binary");
  const args = ["--mcp", "--project", root, ...(writesAllowed() ? ["--allow-writes"] : [])];
  return { command, args };
}

/** A server name Claude shows, from the project folder: "scribe-thesis". */
const serverName = () => `scribe-${baseName(root ?? "project").toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-|-$/g, "") || "project"}`;

async function copy(text: string, what: string) {
  try {
    await navigator.clipboard.writeText(text);
    setStatus(`Copied ${what}`, "ok");
  } catch {
    setStatus(`Couldn't copy ${what}`, "err");
  }
}

$("mcp-code").addEventListener("click", async () => {
  const server = await serverCommand();
  if (!server) return;
  const line = `claude mcp add --transport stdio ${serverName()} -- ${[server.command, ...server.args].map(quote).join(" ")}`;
  await copy(line, "the command for Claude Code: run it in a terminal");
});

$("mcp-desktop").addEventListener("click", async () => {
  const server = await serverCommand();
  if (!server) return;
  const entry = { mcpServers: { [serverName()]: server } };
  await copy(JSON.stringify(entry, null, 2), "the entry for claude_desktop_config.json (Claude Desktop > Settings > Developer > Edit Config)");
});

const box = $<HTMLInputElement>("mcp-writes");
box.checked = writesAllowed();
box.addEventListener("change", () => {
  try { localStorage.setItem(WRITES, String(box.checked)); } catch {}
});
