// The Python language server (BasedPyright, Pyright or python-lsp-server) for .py files: completion,
// hover cards, go to definition (F12 or ⌘-click) and diagnostics as you type, which go to the
// Problems list. src-tauri/src/lsp.rs runs the server and frames messages; the protocol is spoken
// here. Which server to use is a preference of this computer (localStorage `scribe.lsp`).
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { EditorView, hoverTooltip, keymap, ViewPlugin } from "@codemirror/view";
import { EditorState, Extension, Prec } from "@codemirror/state";
import { autocompletion, Completion, CompletionContext, CompletionResult } from "@codemirror/autocomplete";
import { globalCompletion, localCompletionSource } from "@codemirror/lang-python";
import { $, current, isMac, logPanel, root, setLogView, setStatus } from "./core";
import { renderMarkdown } from "./markdown";
import { clearCodeDiagnostics, CodeDiagnostic, setCodeDiagnostics } from "./problems";
import { revealLine } from "./project";

export type ServerChoice = "auto" | "basedpyright" | "pyright" | "pylsp" | "off";
const CHOICES: ServerChoice[] = ["auto", "basedpyright", "pyright", "pylsp", "off"];
const NAMES: Record<string, string> = { basedpyright: "BasedPyright", pyright: "Pyright", pylsp: "python-lsp-server" };

function loadChoice(): ServerChoice {
  try {
    const saved = localStorage.getItem("scribe.lsp") as ServerChoice | null;
    return saved && CHOICES.includes(saved) ? saved : "auto";
  } catch { return "auto"; }
}

let choice = loadChoice();

// ---------- the server's state ----------
interface Started { session: number; name: string; path: string; }

/** The running server's session id; messages from any other session are from one we replaced. */
let session = 0;
let serverName = "";
let serverRoot: string | null = null;
/** Resolved once `initialize` has been answered; null while no server is starting or running. */
let ready: Promise<boolean> | null = null;
let live = false;
let capabilities: any = {};
/** Nothing to run (none installed, or it failed to start) for this root and choice: don't retry on every file. */
let unavailable = false;
let stopping = false;

let nextId = 1;
const pending = new Map<number, { resolve(v: any): void; reject(e: Error): void }>();

/** Documents the server has open: the version and text it last saw. */
const synced = new Map<string, { version: number; text: string }>();
/** Latest text of every .py editor, so they can be opened once the server is up. */
const wanted = new Map<string, string>();
const changeTimers = new Map<string, number>();

// ---------- the Python output tab ----------
const MAX_LOG = 200_000;

function log(text: string) {
  const el = $("lsp-log");
  const atEnd = el.scrollTop + el.clientHeight >= el.scrollHeight - 4;
  let next = (el.textContent ?? "") + text.replace(/\s+$/, "") + "\n";
  if (next.length > MAX_LOG) next = next.slice(next.length - MAX_LOG);
  el.textContent = next;
  if (atEnd) el.scrollTop = el.scrollHeight;
}

function renderState() {
  const el = $("lsp-state");
  if (choice === "off") el.textContent = "Off";
  else if (live) el.textContent = `${NAMES[serverName] ?? serverName} is running`;
  else if (ready) el.textContent = "Starting…";
  else if (unavailable) el.textContent = choice === "auto" ? "None installed" : `${NAMES[choice]} is not installed`;
  else el.textContent = "Starts when a Python file opens";
}

// ---------- JSON-RPC ----------
function send(message: object) {
  return invoke("lsp_send", { message: JSON.stringify({ jsonrpc: "2.0", ...message }) });
}

function request<T = any>(method: string, params: unknown, timeout = 20_000): Promise<T> {
  const id = nextId++;
  return new Promise<T>((resolve, reject) => {
    const timer = window.setTimeout(() => {
      pending.delete(id);
      reject(new Error(`${method} timed out`));
    }, timeout);
    pending.set(id, {
      resolve: (v) => { clearTimeout(timer); resolve(v); },
      reject: (e) => { clearTimeout(timer); reject(e); },
    });
    send({ id, method, params }).catch((e) => {
      pending.delete(id);
      clearTimeout(timer);
      reject(new Error(String(e)));
    });
  });
}

const notify = (method: string, params: unknown) => send({ method, params }).catch(() => {});

/** Asks the running server, or returns null when there is none (completion falls back then). */
async function ask<T = any>(method: string, params: unknown): Promise<T | null> {
  if (!ready || !(await ready)) return null;
  try { return await request<T>(method, params); } catch { return null; }
}

// Pyright's "standard" checking rather than BasedPyright's strict default: a paper's scripts are
// mostly untyped numpy and pandas, and "type is unknown" on every line helps no one. A project's
// own pyrightconfig.json or pyproject.toml overrides this.
const ANALYSIS = { typeCheckingMode: "standard" };

// What the server may ask of us.
function answer(method: string, params: any): unknown {
  switch (method) {
    case "workspace/configuration":
      return (params?.items ?? []).map((item: any) => {
        const section: string = item.section ?? "";
        if (/^(python|pyright|basedpyright)$/.test(section)) return { analysis: ANALYSIS };
        return /\.analysis$/.test(section) ? ANALYSIS : {};
      });
    case "workspace/workspaceFolders": return serverRoot ? [{ uri: pathUri(serverRoot), name: serverRoot.split(/[\\/]/).pop() }] : [];
    default: return null; // registerCapability, workDoneProgress/create and the like
  }
}

const SEVERITY: CodeDiagnostic["severity"][] = ["error", "error", "warning", "info", "hint"];
const LEVEL = ["", "error", "warning", "info", "log"];

function received(message: any) {
  if (message.id !== undefined && message.method === undefined) {
    const waiting = pending.get(message.id);
    pending.delete(message.id);
    if (message.error) waiting?.reject(new Error(message.error.message));
    else waiting?.resolve(message.result);
    return;
  }
  if (message.id !== undefined) {
    const known = ["workspace/configuration", "workspace/workspaceFolders", "client/registerCapability", "client/unregisterCapability", "window/workDoneProgress/create"];
    send(known.includes(message.method)
      ? { id: message.id, result: answer(message.method, message.params) }
      : { id: message.id, error: { code: -32601, message: `${message.method} is not supported` } }).catch(() => {});
    return;
  }
  const params = message.params;
  switch (message.method) {
    case "textDocument/publishDiagnostics": {
      const rel = uriRel(params.uri);
      if (!rel) return;
      setCodeDiagnostics(rel, (params.diagnostics ?? []).map((d: any): CodeDiagnostic => ({
        line: d.range.start.line + 1,
        col: d.range.start.character,
        endLine: d.range.end.line + 1,
        endCol: d.range.end.character,
        severity: SEVERITY[d.severity ?? 1] ?? "error",
        message: d.message,
        source: [d.source ?? serverName, d.code].filter((part) => part !== undefined && part !== "").join(" · "),
        unnecessary: (d.tags ?? []).includes(1),
      })));
      return;
    }
    case "window/logMessage":
    case "window/showMessage":
      log(`[${LEVEL[params.type] ?? "info"}] ${params.message}`);
      if (message.method === "window/showMessage" && params.type === 1) setStatus(`Python language server: ${params.message}`, "err");
      return;
  }
}

listen<{ session: number; text: string }>("lsp-message", ({ payload }) => {
  if (payload.session !== session) return;
  try { received(JSON.parse(payload.text)); } catch (e) { log(`[client] unreadable message: ${e}`); }
});

listen<{ session: number; text: string }>("lsp-log", ({ payload }) => {
  if (payload.session === session) log(payload.text);
});

listen<number>("lsp-exit", ({ payload }) => {
  if (payload !== session) return;
  const unexpected = live && !stopping;
  forgetServer();
  log("[client] the language server stopped");
  if (unexpected) {
    unavailable = true; // a server that crashes would crash again on the next file
    setStatus("The Python language server stopped. Build > Restart Python Language Server starts it again.", "err");
  }
  renderState();
});

function forgetServer() {
  session = 0;
  live = false;
  ready = null;
  capabilities = {};
  synced.clear();
  for (const timer of changeTimers.values()) clearTimeout(timer);
  changeTimers.clear();
  for (const waiting of pending.values()) waiting.reject(new Error("the language server stopped"));
  pending.clear();
  clearCodeDiagnostics();
}

// ---------- paths ----------
const slashes = (path: string) => path.replace(/\\/g, "/");

function pathUri(abs: string): string {
  let path = slashes(abs);
  if (!path.startsWith("/")) path = "/" + path; // C:/… on Windows
  return "file://" + path.split("/").map(encodeURIComponent).join("/");
}

const relUri = (rel: string) => pathUri(`${serverRoot ?? root}/${rel}`);

/** An absolute path from a file:// URI. */
function uriPath(uri: string): string | null {
  if (!uri.startsWith("file://")) return null;
  const path = decodeURIComponent(uri.slice(7));
  return /^\/[A-Za-z]:/.test(path) ? path.slice(1) : path;
}

/** The project-relative path of a URI, or null when it is outside the project. */
function uriRel(uri: string): string | null {
  const path = uriPath(uri);
  const base = serverRoot && slashes(serverRoot).replace(/\/$/, "");
  if (!path || !base) return null;
  const windows = /^[A-Za-z]:/.test(base);
  const same = (a: string, b: string) => (windows ? a.toLowerCase() === b.toLowerCase() : a === b);
  const prefix = path.slice(0, base.length + 1);
  return same(prefix, base + "/") ? path.slice(base.length + 1) : null;
}

const position = (state: EditorState, pos: number) => {
  const line = state.doc.lineAt(pos);
  return { line: line.number - 1, character: pos - line.from };
};

function offset(state: EditorState, p: { line: number; character: number }): number {
  const line = state.doc.line(Math.min(Math.max(p.line + 1, 1), state.doc.lines));
  return Math.min(line.from + p.character, line.to);
}

// ---------- starting and stopping ----------
async function startServer(): Promise<boolean> {
  const projectRoot = root;
  if (!projectRoot) return false;
  serverRoot = projectRoot;
  let started: Started | null;
  try {
    started = await invoke<Started | null>("lsp_start", { root: projectRoot, choice });
  } catch (e) {
    log(`[client] couldn't start the language server: ${e}`);
    started = null;
  }
  if (!started) {
    log(choice === "auto"
      ? "[client] No Python language server found. Settings > Python > Install BasedPyright sets one up,\n"
        + "         or install one yourself: pip install basedpyright (or pyright, or python-lsp-server)."
      : `[client] ${NAMES[choice]} was not found on PATH.`);
    return false;
  }
  if (root !== projectRoot) { // the project closed while it started
    await invoke("lsp_stop").catch(() => {});
    return false;
  }
  session = started.session;
  serverName = started.name;
  log(`[client] ${NAMES[started.name] ?? started.name}: ${started.path}`);
  try {
    const result = await request("initialize", {
      processId: null,
      clientInfo: { name: "Scribe" },
      rootUri: pathUri(projectRoot),
      rootPath: projectRoot,
      workspaceFolders: [{ uri: pathUri(projectRoot), name: projectRoot.split(/[\\/]/).pop() }],
      capabilities: {
        general: { positionEncodings: ["utf-16"] },
        textDocument: {
          synchronization: { didSave: true, dynamicRegistration: false },
          completion: {
            completionItem: { snippetSupport: false, documentationFormat: ["markdown", "plaintext"], deprecatedSupport: true },
            contextSupport: true,
          },
          hover: { contentFormat: ["markdown", "plaintext"] },
          definition: { linkSupport: true },
          publishDiagnostics: { relatedInformation: false, tagSupport: { valueSet: [1, 2] } },
        },
        workspace: { configuration: true, workspaceFolders: true },
        window: { workDoneProgress: false },
      },
    }, 60_000);
    capabilities = result?.capabilities ?? {};
    await notify("initialized", {});
    await notify("workspace/didChangeConfiguration", { settings: {} });
  } catch (e) {
    log(`[client] initialize failed: ${e}`);
    await invoke("lsp_stop").catch(() => {});
    return false;
  }
  live = true;
  for (const [rel, text] of wanted) openOnServer(rel, text);
  return true;
}

/** Starts the server for this project unless it is running, starting, off or missing. */
function ensureServer() {
  if (!root || choice === "off" || ready || unavailable) return;
  ready = startServer().then((ok) => {
    if (!ok) {
      forgetServer();
      unavailable = true;
    }
    renderState();
    return ok;
  });
  renderState();
}

/** Stops the server and forgets the project's Python files (a project closed). */
export async function stopLanguageServer() {
  stopping = true;
  try { await invoke("lsp_stop"); } catch {}
  stopping = false;
  forgetServer();
  wanted.clear();
  serverRoot = null;
  unavailable = false;
  renderState();
}

export async function restartLanguageServer() {
  if (!root) return;
  const keep = new Map(wanted);
  await stopLanguageServer();
  for (const [rel, text] of keep) wanted.set(rel, text);
  $("lsp-log").textContent = "";
  if (choice === "off") return;
  ensureServer();
  if (ready && (await ready)) setStatus(`${NAMES[serverName] ?? serverName} restarted`, "ok");
  else showPythonOutput();
}

export function showPythonOutput() {
  setLogView("python");
  logPanel.hidden = false;
}

export async function installLanguageServer() {
  const button = $<HTMLButtonElement>("lsp-install");
  button.disabled = true;
  setStatus("Installing BasedPyright…", "busy");
  log("[client] installing BasedPyright into Scribe's tools folder…");
  try {
    log(await invoke<string>("lsp_install"));
    setStatus("BasedPyright installed", "ok");
    await restartLanguageServer();
  } catch (e) {
    log(String(e));
    setStatus("Couldn't install BasedPyright. The Python tab of the log says why.", "err");
    showPythonOutput();
  } finally {
    button.disabled = false;
  }
}

// ---------- documents ----------
function openOnServer(rel: string, text: string) {
  if (!live) return;
  const had = synced.get(rel);
  if (had) {
    if (had.text !== text) sendChange(rel, text);
    return;
  }
  synced.set(rel, { version: 1, text });
  notify("textDocument/didOpen", { textDocument: { uri: relUri(rel), languageId: "python", version: 1, text } });
}

function sendChange(rel: string, text: string) {
  const doc = synced.get(rel);
  if (!live || !doc || doc.text === text) return;
  doc.version++;
  doc.text = text;
  // the whole text each time: every server accepts it, and a paper's scripts are small
  notify("textDocument/didChange", { textDocument: { uri: relUri(rel), version: doc.version }, contentChanges: [{ text }] });
}

/** Sends a pending change now, so a request about the text sees what is on screen. */
function flush(rel: string) {
  const timer = changeTimers.get(rel);
  if (timer === undefined) return;
  clearTimeout(timer);
  changeTimers.delete(rel);
  sendChange(rel, wanted.get(rel) ?? "");
}

function edited(rel: string, text: string) {
  wanted.set(rel, text);
  clearTimeout(changeTimers.get(rel));
  changeTimers.set(rel, window.setTimeout(() => {
    changeTimers.delete(rel);
    sendChange(rel, text);
  }, 250));
}

/** A .py file was saved; notebooks save from their cells, so the text comes from disk. */
export function pythonSaved(rel: string, text: string) {
  if (!rel.endsWith(".py") || !wanted.has(rel)) return;
  clearTimeout(changeTimers.get(rel));
  changeTimers.delete(rel);
  wanted.set(rel, text);
  sendChange(rel, text);
  if (synced.has(rel)) notify("textDocument/didSave", { textDocument: { uri: relUri(rel) } });
}

/** A .py tab closed (or its file is gone): the server forgets it and clears its diagnostics. */
export function pythonClosed(rel: string) {
  if (!wanted.delete(rel)) return;
  clearTimeout(changeTimers.get(rel));
  changeTimers.delete(rel);
  if (synced.delete(rel)) notify("textDocument/didClose", { textDocument: { uri: relUri(rel) } });
  setCodeDiagnostics(rel, []);
}

// ---------- completion ----------
// CompletionItemKind → CodeMirror's icon names
const KIND: Record<number, string> = {
  1: "text", 2: "method", 3: "function", 4: "function", 5: "property", 6: "variable", 7: "class", 8: "interface",
  9: "namespace", 10: "property", 11: "variable", 12: "constant", 13: "enum", 14: "keyword", 15: "text",
  17: "text", 18: "variable", 20: "constant", 21: "constant", 22: "class", 23: "keyword", 24: "keyword", 25: "type",
};

function markupText(content: any): string {
  if (!content) return "";
  if (typeof content === "string") return content;
  if (Array.isArray(content)) return content.map(markupText).filter(Boolean).join("\n\n");
  if ("language" in content) return "```" + content.language + "\n" + content.value + "\n```";
  return content.kind === "plaintext" ? "```text\n" + content.value + "\n```" : content.value ?? "";
}

function documentation(detail: string | undefined, doc: any): Node | null {
  const text = [detail && "```python\n" + detail + "\n```", markupText(doc)].filter(Boolean).join("\n\n");
  if (!text) return null;
  const el = document.createElement("div");
  el.className = "cm-lsp-doc";
  el.innerHTML = renderMarkdown(text); // sanitised
  return el;
}

function pythonCompletion(rel: string) {
  return async (context: CompletionContext): Promise<CompletionResult | null> => {
    const word = context.matchBefore(/\w*/)!;
    const before = context.state.sliceDoc(word.from - 1, word.from);
    const trigger = before === "." && word.from === word.to ? "." : undefined;
    if (!context.explicit && !trigger && word.from === word.to) return null;
    if (!live) {
      return (await localCompletionSource(context)) ?? (await globalCompletion(context));
    }
    flush(rel);
    const result = await ask("textDocument/completion", {
      textDocument: { uri: relUri(rel) },
      position: position(context.state, context.pos),
      context: trigger ? { triggerKind: 2, triggerCharacter: trigger } : { triggerKind: 1 },
    });
    if (!result || context.aborted) return null;
    const items: any[] = Array.isArray(result) ? result : result.items ?? [];
    if (!items.length) return null;
    const order = [...items].sort((a, b) => (a.sortText ?? a.label).localeCompare(b.sortText ?? b.label));
    const rank = new Map(order.map((item, i) => [item, i]));
    let from = word.from;
    const options: Completion[] = items.map((item) => {
      const edit = item.textEdit;
      const range = edit?.range ?? edit?.insert;
      if (range && range.start.line === range.end.line) from = Math.min(from, offset(context.state, range.start));
      const option: Completion = {
        label: item.label,
        apply: edit?.newText ?? item.insertText ?? item.label,
        detail: item.labelDetails?.description ?? (item.detail && item.detail.length < 40 ? item.detail : undefined),
        type: KIND[item.kind] ?? "variable",
        boost: Math.round(40 - (80 * rank.get(item)!) / items.length),
      };
      if (item.documentation || item.detail) option.info = () => documentation(item.detail, item.documentation);
      else if (capabilities.completionProvider?.resolveProvider) {
        option.info = async () => {
          const full = await ask("completionItem/resolve", item);
          return full ? documentation(full.detail, full.documentation) : null;
        };
      }
      return option;
    });
    return { from, options, validFor: result.isIncomplete ? undefined : /^\w*$/ };
  };
}

// ---------- hover and go to definition ----------
function pythonHover(rel: string) {
  return hoverTooltip(async (target, pos) => {
    if (!live) return null;
    flush(rel);
    const result = await ask("textDocument/hover", { textDocument: { uri: relUri(rel) }, position: position(target.state, pos) });
    const text = markupText(result?.contents).trim();
    if (!text) return null;
    const start = result.range ? offset(target.state, result.range.start) : pos;
    const end = result.range ? offset(target.state, result.range.end) : pos;
    return {
      pos: start,
      end,
      above: true,
      create: () => {
        const dom = document.createElement("div");
        dom.className = "cm-lsp-hover";
        dom.innerHTML = renderMarkdown(text); // sanitised
        return { dom };
      },
    };
  }, { hoverTime: 400 });
}

async function goToDefinition(target: EditorView, rel: string, pos: number): Promise<boolean> {
  if (!live) {
    setStatus(choice === "off" ? "The Python language server is off (Settings > Python)" : "The Python language server isn't running", "err");
    return false;
  }
  flush(rel);
  const result = await ask("textDocument/definition", { textDocument: { uri: relUri(rel) }, position: position(target.state, pos) });
  const first = Array.isArray(result) ? result[0] : result;
  if (!first) {
    setStatus("No definition found", "");
    return false;
  }
  const uri: string = first.targetUri ?? first.uri;
  const range = first.targetSelectionRange ?? first.range;
  const there = uriRel(uri);
  if (there === rel) {
    const at = offset(target.state, range.start);
    target.dispatch({ selection: { anchor: at }, effects: EditorView.scrollIntoView(at, { y: "center" }) });
    target.focus();
  } else if (there) {
    await revealLine(there, range.start.line + 1, range.start.character);
  } else {
    setStatus(`Defined outside the project: ${uriPath(uri)}:${range.start.line + 1}`, "");
  }
  return true;
}

/** F12 / Go to Definition from the menu: the symbol at the main editor's cursor. */
export function definitionAtCursor(target: EditorView) {
  const rel = target.dom.getAttribute("data-path") ?? current;
  if (!rel?.endsWith(".py")) return;
  goToDefinition(target, rel, target.state.selection.main.head);
}

const goKey = (e: MouseEvent) => (isMac ? e.metaKey : e.ctrlKey) && !e.altKey && !e.shiftKey;

// ---------- the editor extension ----------
/** Language-server features for one .py editor; nothing for other files. */
export function pythonLanguageServer(rel: string): Extension {
  if (!rel.endsWith(".py")) return [];
  const sync = ViewPlugin.define((target) => {
    wanted.set(rel, target.state.doc.toString());
    ensureServer();
    openOnServer(rel, target.state.doc.toString());
    return {
      update(u) {
        if (u.docChanged) edited(rel, u.state.doc.toString());
      },
    };
  });
  return [
    sync,
    autocompletion({ override: [pythonCompletion(rel)] }),
    pythonHover(rel),
    Prec.high(keymap.of([{ key: "F12", run: (target) => (goToDefinition(target, rel, target.state.selection.main.head), true) }])),
    EditorView.domEventHandlers({
      mousedown(e, target) {
        if (e.button !== 0 || !goKey(e) || !live) return false;
        const pos = target.posAtCoords({ x: e.clientX, y: e.clientY });
        if (pos === null) return false;
        e.preventDefault();
        goToDefinition(target, rel, pos);
        return true;
      },
    }),
  ];
}

// ---------- settings ----------
const select = $<HTMLSelectElement>("setting-lsp");
select.value = choice;
select.addEventListener("change", () => {
  choice = select.value as ServerChoice;
  try { localStorage.setItem("scribe.lsp", choice); } catch {}
  if (choice === "off") {
    const keep = new Map(wanted);
    stopLanguageServer().then(() => { for (const [rel, text] of keep) wanted.set(rel, text); });
  } else restartLanguageServer();
});
$("lsp-install").addEventListener("click", installLanguageServer);
renderState();
