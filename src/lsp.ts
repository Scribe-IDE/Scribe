// The Python language server (BasedPyright, Pyright or python-lsp-server) for .py files: completion,
// hover cards, go to definition (F12 or ⌘-click) and diagnostics as you type, which go to the
// Problems list. src-tauri/src/lsp.rs runs the server and frames messages; the protocol is spoken
// here. Which server to use is a preference of this computer (localStorage `scribe.lsp`).
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { EditorView, hoverTooltip, keymap, showTooltip, Tooltip, ViewPlugin } from "@codemirror/view";
import { EditorState, Extension, Prec, StateEffect, StateField } from "@codemirror/state";
import { autocompletion, Completion, CompletionContext, CompletionResult } from "@codemirror/autocomplete";
import { globalCompletion, localCompletionSource } from "@codemirror/lang-python";
import { $, current, isMac, logPanel, root, setLogView, setStatus } from "./core";
import { Diagnostic, setDiagnostics } from "@codemirror/lint";
import { cellAt, CellDocument, cellDocument, CellSource } from "./cellsource";
import { renderMarkdown } from "./markdown";
import { clearCodeDiagnostics, CodeDiagnostic, Reference, setCodeDiagnostics, setReferences } from "./problems";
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
/** The project's interpreter (python.rs), so imports resolve against its packages (.venv and all). */
let pythonPath: string | null = null;

const serverSettings = () => ({
  python: { ...(pythonPath ? { pythonPath } : {}), analysis: ANALYSIS },
  pylsp: pythonPath ? { plugins: { jedi: { environment: pythonPath } } } : {},
});

// What the server may ask of us.
function answer(method: string, params: any): unknown {
  switch (method) {
    case "workspace/configuration":
      return (params?.items ?? []).map((item: any) => {
        const section: string = item.section ?? "";
        if (section === "python") return serverSettings().python;
        if (section === "pylsp") return serverSettings().pylsp;
        if (/^(pyright|basedpyright)$/.test(section)) return { analysis: ANALYSIS };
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
      const found = (params.diagnostics ?? []).map((d: any): CodeDiagnostic => ({
        line: d.range.start.line + 1,
        col: d.range.start.character,
        endLine: d.range.end.line + 1,
        endCol: d.range.end.character,
        severity: SEVERITY[d.severity ?? 1] ?? "error",
        message: d.message,
        source: [d.source ?? serverName, d.code].filter((part) => part !== undefined && part !== "").join(" · "),
        unnecessary: (d.tags ?? []).includes(1),
      }));
      if (notebook?.key === rel) showCellDiagnostics(notebook, found);
      else if (!virtualDocs.has(rel)) setCodeDiagnostics(rel, found);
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
  pythonPath = await invoke<{ path: string }>("python_info", { root: projectRoot }).then((p) => p.path, () => null);
  log(`[client] Python: ${pythonPath ?? "none found; imports are resolved without one"}`);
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
          references: {},
          rename: { prepareSupport: true },
          signatureHelp: { signatureInformation: { documentationFormat: ["markdown", "plaintext"], parameterInformation: { labelOffsetSupport: true }, activeParameterSupport: true }, contextSupport: true },
          publishDiagnostics: { relatedInformation: false, tagSupport: { valueSet: [1, 2] } },
        },
        workspace: { configuration: true, workspaceFolders: true },
        window: { workDoneProgress: false },
      },
    }, 60_000);
    capabilities = result?.capabilities ?? {};
    await notify("initialized", {});
    await notify("workspace/didChangeConfiguration", { settings: serverSettings() });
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

// ---------- where a request points ----------
/** A document the server knows and how an editor's positions map onto it: a whole .py file, or one
 *  notebook cell inside the notebook's virtual document (lines shifted by the cell's start). */
export interface DocRef {
  /** Key of the synced document: the project-relative path the server sees. */
  key: string;
  /** Editor offset → server position. */
  at(state: EditorState, pos: number): { line: number; character: number };
  /** Server position → editor offset, or null when it lies outside this editor (another cell). */
  back(state: EditorState, p: { line: number; character: number }): number | null;
  /** Shows a server position of this same document; false when it can't. */
  reveal(target: EditorView, p: { line: number; character: number }): boolean;
}

export function fileRef(rel: string): DocRef {
  return {
    key: rel,
    at: position,
    back: offset,
    reveal(target, p) {
      const at = offset(target.state, p);
      target.dispatch({ selection: { anchor: at }, effects: EditorView.scrollIntoView(at, { y: "center" }) });
      target.focus();
      return true;
    },
  };
}

const docParams = (ref: DocRef, state: EditorState, pos: number) => {
  flush(ref.key);
  return { textDocument: { uri: relUri(ref.key) }, position: ref.at(state, pos) };
};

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

/** Completion from the server; `fallback` answers while no server is running. */
export function pythonCompletion(ref: DocRef, fallback?: (context: CompletionContext) => CompletionResult | null | Promise<CompletionResult | null>) {
  return async (context: CompletionContext): Promise<CompletionResult | null> => {
    const word = context.matchBefore(/\w*/)!;
    const before = context.state.sliceDoc(word.from - 1, word.from);
    const trigger = before === "." && word.from === word.to ? "." : undefined;
    if (!context.explicit && !trigger && word.from === word.to) return null;
    if (!live) {
      if (fallback) return fallback(context);
      return (await localCompletionSource(context)) ?? (await globalCompletion(context));
    }
    const result = await ask("textDocument/completion", {
      ...docParams(ref, context.state, context.pos),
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
      if (range && range.start.line === range.end.line) {
        const start = ref.back(context.state, range.start);
        if (start !== null) from = Math.min(from, start);
      }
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

// ---------- hover ----------
function pythonHover(ref: DocRef) {
  return hoverTooltip(async (target, pos) => {
    if (!live) return null;
    const result = await ask("textDocument/hover", docParams(ref, target.state, pos));
    const text = markupText(result?.contents).trim();
    if (!text) return null;
    const start = (result.range && ref.back(target.state, result.range.start)) ?? pos;
    const end = (result.range && ref.back(target.state, result.range.end)) ?? pos;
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

// ---------- signature help ----------
const setSignature = StateEffect.define<Tooltip | null>();

const signatureField = StateField.define<Tooltip | null>({
  create: () => null,
  update(tip, tr) {
    for (const effect of tr.effects) if (effect.is(setSignature)) return effect.value;
    if (tip && tr.docChanged) return { ...tip, pos: tr.changes.mapPos(tip.pos) };
    return tip;
  },
  provide: (field) => showTooltip.from(field),
});

function signatureDom(help: any): HTMLElement | null {
  const signature = help?.signatures?.[help.activeSignature ?? 0] ?? help?.signatures?.[0];
  if (!signature) return null;
  const dom = document.createElement("div");
  dom.className = "cm-lsp-signature";
  const head = document.createElement("code");
  const label: string = signature.label;
  const active = signature.activeParameter ?? help.activeParameter ?? 0;
  const param = signature.parameters?.[active];
  let range: [number, number] | null = null;
  if (param) {
    if (Array.isArray(param.label)) range = param.label;
    else {
      const at = label.indexOf(param.label, label.indexOf("("));
      if (at >= 0) range = [at, at + param.label.length];
    }
  }
  if (range) {
    const strong = document.createElement("strong");
    strong.textContent = label.slice(range[0], range[1]);
    head.append(label.slice(0, range[0]), strong, label.slice(range[1]));
  } else head.textContent = label;
  dom.appendChild(head);
  const docs = [param && markupText(param.documentation), markupText(signature.documentation)].filter(Boolean).join("\n\n").trim();
  if (docs) {
    const more = document.createElement("div");
    more.className = "cm-lsp-signature-doc";
    more.innerHTML = renderMarkdown(docs); // sanitised
    dom.appendChild(more);
  }
  return dom;
}

function signatureHelp(ref: DocRef): Extension {
  return [
    signatureField,
    ViewPlugin.define((target) => {
      let timer = 0;
      let asked = 0;
      const ask_ = (trigger?: string) => {
        clearTimeout(timer);
        timer = window.setTimeout(async () => {
          const mine = ++asked;
          const pos = target.state.selection.main.head;
          const open = target.state.field(signatureField) !== null;
          const help = await ask("textDocument/signatureHelp", {
            ...docParams(ref, target.state, pos),
            context: { triggerKind: trigger ? 2 : 3, triggerCharacter: trigger, isRetrigger: open },
          });
          if (mine !== asked) return;
          const dom = signatureDom(help);
          target.dispatch({ effects: setSignature.of(dom ? { pos: target.state.selection.main.head, above: true, create: () => ({ dom }) } : null) });
        }, trigger ? 0 : 120);
      };
      return {
        update(u) {
          if (!live || !capabilities.signatureHelpProvider) return;
          const open = u.state.field(signatureField) !== null;
          if (u.docChanged) {
            let typed = "";
            u.changes.iterChanges((_a, _b, _c, _d, text) => { typed = text.toString(); });
            if (typed === "(" || typed === "," || typed === "()") return ask_(typed.charAt(0));
            if (typed === ")" && open) return u.view.dispatch({ effects: setSignature.of(null) });
          }
          if (open && (u.docChanged || u.selectionSet)) ask_();
        },
        destroy() { clearTimeout(timer); },
      };
    }),
    keymap.of([{
      key: "Escape",
      run: (target) => {
        if (!target.state.field(signatureField, false)) return false;
        target.dispatch({ effects: setSignature.of(null) });
        return true;
      },
    }]),
  ];
}

// ---------- go to definition ----------
async function goToDefinition(target: EditorView, ref: DocRef, pos: number): Promise<boolean> {
  if (!live) {
    setStatus(choice === "off" ? "The Python language server is off (Settings > Python)" : "The Python language server isn't running", "err");
    return false;
  }
  const result = await ask("textDocument/definition", docParams(ref, target.state, pos));
  const first = Array.isArray(result) ? result[0] : result;
  if (!first) {
    setStatus("No definition found", "");
    return false;
  }
  const uri: string = first.targetUri ?? first.uri;
  const range = first.targetSelectionRange ?? first.range;
  const there = uriRel(uri);
  if (there === ref.key) ref.reveal(target, range.start);
  else if (there && virtualDocs.has(there)) virtualDocs.get(there)!.reveal(range.start);
  else if (there) await revealLine(there, range.start.line + 1, range.start.character);
  else setStatus(`Defined outside the project: ${uriPath(uri)}:${range.start.line + 1}`, "");
  return true;
}

// ---------- find references ----------
async function findReferences(target: EditorView, ref: DocRef, pos: number) {
  if (!live) return goToDefinition(target, ref, pos); // reports why nothing can happen
  const word = target.state.wordAt(pos);
  const name = word ? target.state.sliceDoc(word.from, word.to) : "symbol";
  const found: any[] | null = await ask("textDocument/references", { ...docParams(ref, target.state, pos), context: { includeDeclaration: true } });
  if (!found?.length) {
    setStatus(`No references to ${name} found`, "");
    return;
  }
  const texts = new Map<string, string[]>();
  const lineOf = async (rel: string, line: number) => {
    if (!texts.has(rel)) {
      const open = synced.get(rel)?.text;
      const text = open ?? (await invoke<string>("read_file", { root, rel }).catch(() => ""));
      texts.set(rel, text.split("\n"));
    }
    return texts.get(rel)![line] ?? "";
  };
  const refs: Reference[] = [];
  for (const loc of found) {
    const rel = uriRel(loc.uri);
    if (!rel) continue;
    const text = await lineOf(rel, loc.range.start.line);
    const shown = virtualDocs.get(rel)?.locate(loc.range.start);
    refs.push(shown
      ? { file: shown.file, line: shown.line, col: loc.range.start.character, text, cell: shown.cell }
      : { file: rel, line: loc.range.start.line + 1, col: loc.range.start.character, text });
  }
  refs.sort((a, b) => a.file.localeCompare(b.file) || a.line - b.line);
  setReferences(`References to ${name}`, refs);
}

// ---------- rename ----------
type TextEdit = { range: { start: { line: number; character: number }; end: { line: number; character: number } }; newText: string };

function applyEdits(state: EditorState, edits: TextEdit[], map: (state: EditorState, p: { line: number; character: number }) => number | null = offset) {
  const changes = [];
  for (const e of edits) {
    const from = map(state, e.range.start);
    const to = map(state, e.range.end);
    if (from === null || to === null) continue;
    changes.push({ from, to, insert: e.newText });
  }
  return changes;
}

/** Applies a rename's WorkspaceEdit: the open editor through a transaction, other files on disk. */
async function applyWorkspaceEdit(target: EditorView, ref: DocRef, edit: any): Promise<number> {
  const byUri = new Map<string, TextEdit[]>();
  for (const [uri, edits] of Object.entries(edit?.changes ?? {})) byUri.set(uri, edits as TextEdit[]);
  for (const change of edit?.documentChanges ?? []) {
    if (change.textDocument && change.edits) byUri.set(change.textDocument.uri, [...(byUri.get(change.textDocument.uri) ?? []), ...change.edits]);
  }
  let files = 0;
  const outside: string[] = [];
  for (const [uri, edits] of byUri) {
    const rel = uriRel(uri);
    if (!rel) { outside.push(uriPath(uri) ?? uri); continue; }
    files++;
    if (rel === ref.key && !virtualDocs.has(rel)) {
      target.dispatch({ changes: applyEdits(target.state, edits), userEvent: "input.rename" });
    } else if (virtualDocs.has(rel)) {
      virtualDocs.get(rel)!.apply(edits);
    } else if (rel === current && !$("editor").hidden) {
      const { view } = await import("./editor");
      view.dispatch({ changes: applyEdits(view.state, edits), userEvent: "input.rename" });
    } else {
      const before = await invoke<string>("read_file", { root, rel });
      const state = EditorState.create({ doc: before });
      const after = state.update({ changes: applyEdits(state, edits) }).state.doc.toString();
      await invoke("write_file", { root, rel, content: after });
      pythonSaved(rel, after);
    }
  }
  if (outside.length) log(`[client] rename skipped files outside the project:\n  ${outside.join("\n  ")}`);
  return files;
}

function renameAt(target: EditorView, ref: DocRef): boolean {
  if (!live) {
    goToDefinition(target, ref, target.state.selection.main.head); // reports why nothing can happen
    return true;
  }
  const pos = target.state.selection.main.head;
  (async () => {
    let from = pos;
    let to = pos;
    let placeholder = "";
    if (capabilities.renameProvider?.prepareProvider) {
      const prepared = await ask("textDocument/prepareRename", docParams(ref, target.state, pos));
      if (!prepared) {
        setStatus("Nothing to rename here", "");
        return;
      }
      const range = prepared.range ?? (prepared.start ? prepared : null);
      if (range) {
        from = ref.back(target.state, range.start) ?? pos;
        to = ref.back(target.state, range.end) ?? pos;
      }
      placeholder = prepared.placeholder ?? target.state.sliceDoc(from, to);
    }
    if (from === to) {
      const word = target.state.wordAt(pos);
      if (!word) { setStatus("Nothing to rename here", ""); return; }
      from = word.from;
      to = word.to;
      placeholder ||= target.state.sliceDoc(from, to);
    }
    const name = await askName(target, from, placeholder);
    if (!name || name === placeholder) return;
    const edit = await ask("textDocument/rename", { ...docParams(ref, target.state, from), newName: name });
    if (!edit) {
      setStatus(`Couldn't rename ${placeholder}`, "err");
      return;
    }
    const files = await applyWorkspaceEdit(target, ref, edit);
    setStatus(`Renamed ${placeholder} to ${name}${files > 1 ? ` in ${files} files` : ""}`, "ok");
  })();
  return true;
}

/** A small field over the symbol for its new name; resolves to null when cancelled. */
function askName(target: EditorView, at: number, value: string): Promise<string | null> {
  return new Promise((resolve) => {
    const box = target.coordsAtPos(at);
    const input = document.createElement("input");
    input.className = "cm-lsp-rename";
    input.value = value;
    input.spellcheck = false;
    input.setAttribute("aria-label", `New name for ${value}`);
    input.style.left = `${box?.left ?? 100}px`;
    input.style.top = `${(box?.bottom ?? 100) + 4}px`;
    let done = false;
    const finish = (result: string | null) => {
      if (done) return;
      done = true;
      input.remove();
      target.focus();
      resolve(result);
    };
    input.addEventListener("keydown", (e) => {
      e.stopPropagation();
      if (e.key === "Enter") { e.preventDefault(); finish(input.value.trim() || null); }
      if (e.key === "Escape") { e.preventDefault(); finish(null); }
    });
    input.addEventListener("blur", () => finish(null));
    document.body.appendChild(input);
    input.focus();
    input.select();
  });
}

/** F12 / F2 / Shift+F12 from the menu: the symbol at the cursor of the editor that has focus. */
export function atCursor(action: "definition" | "rename" | "references") {
  const focused = document.activeElement?.closest(".cm-editor");
  const target = (focused && EditorView.findFromDOM(focused as HTMLElement)) || null;
  const ref = target && refs.get(target);
  if (!target || !ref) return;
  const pos = target.state.selection.main.head;
  if (action === "definition") goToDefinition(target, ref, pos);
  else if (action === "rename") renameAt(target, ref);
  else findReferences(target, ref, pos);
}

/** Which document each editor with language-server features talks about. */
const refs = new WeakMap<EditorView, DocRef>();

const goKey = (e: MouseEvent) => (isMac ? e.metaKey : e.ctrlKey) && !e.altKey && !e.shiftKey;

/** Completion aside, everything the server adds to an editor showing `ref`. */
export function serverFeatures(ref: DocRef): Extension {
  return [
    ViewPlugin.define((target) => {
      refs.set(target, ref);
      return {};
    }),
    pythonHover(ref),
    signatureHelp(ref),
    Prec.high(keymap.of([
      { key: "F12", run: (target) => (goToDefinition(target, ref, target.state.selection.main.head), true) },
      { key: "Shift-F12", run: (target) => (findReferences(target, ref, target.state.selection.main.head), true) },
      { key: "F2", run: (target) => renameAt(target, ref) },
    ])),
    EditorView.domEventHandlers({
      mousedown(e, target) {
        if (e.button !== 0 || !goKey(e) || !live) return false;
        const pos = target.posAtCoords({ x: e.clientX, y: e.clientY });
        if (pos === null) return false;
        e.preventDefault();
        goToDefinition(target, ref, pos);
        return true;
      },
    }),
  ];
}

// ---------- notebooks ----------
// The server sees an open notebook as one virtual Python file next to it (never written to disk),
// made of its code cells (cellsource.ts). Positions in a cell are shifted by the cell's first line.
type Pos = { line: number; character: number };

interface VirtualDoc {
  /** The notebook the virtual document stands for. */
  file: string;
  reveal(p: Pos): void;
  /** Where a position of the virtual document is shown: cell and 1-based line in it. */
  locate(p: Pos): { file: string; line: number; cell: number } | null;
  apply(edits: TextEdit[]): void;
}

const virtualDocs = new Map<string, VirtualDoc>();

interface OpenNotebook {
  file: string;
  key: string;
  doc: CellDocument;
  cells: () => CellSource[];
  views: () => (EditorView | undefined)[];
}

let notebook: OpenNotebook | null = null;

/** analysis/fit.ipynb → analysis/.fit.scribe-cells.py */
function cellsKey(rel: string) {
  const cut = rel.lastIndexOf("/") + 1;
  return `${rel.slice(0, cut)}.${rel.slice(cut).replace(/\.(py|ipynb)$/, "")}.scribe-cells.py`;
}

function cellOffset(nb: OpenNotebook, p: Pos): { view: EditorView; at: number; cell: number } | null {
  const where = cellAt(nb.doc, p.line);
  const target = where && nb.views()[where.cell];
  if (!where || !target) return null;
  return { view: target, at: offset(target.state, { line: where.line, character: p.character }), cell: where.cell };
}

/** The notebook view was (re)drawn: its cells become the virtual document the server checks. */
export function notebookShown(rel: string, cells: () => CellSource[], views: () => (EditorView | undefined)[]) {
  if (notebook && notebook.file !== rel) notebookLeft();
  if (rel.endsWith(".py")) pythonClosed(rel); // the file as text would report the same problems again
  const key = cellsKey(rel);
  const nb: OpenNotebook = { file: rel, key, doc: cellDocument(cells()), cells, views };
  notebook = nb;
  virtualDocs.set(key, {
    file: rel,
    reveal(p) {
      const hit = cellOffset(nb, p);
      if (!hit) return;
      hit.view.dispatch({ selection: { anchor: hit.at }, effects: EditorView.scrollIntoView(hit.at, { y: "center" }) });
      hit.view.focus();
    },
    locate(p) {
      const where = cellAt(nb.doc, p.line);
      return where ? { file: rel, line: where.line + 1, cell: where.cell } : null;
    },
    apply(edits) {
      const byView = new Map<EditorView, { from: number; to: number; insert: string }[]>();
      for (const e of edits) {
        const from = cellOffset(nb, e.range.start);
        const to = cellOffset(nb, e.range.end);
        if (!from || !to || from.view !== to.view) continue;
        byView.set(from.view, [...(byView.get(from.view) ?? []), { from: from.at, to: to.at, insert: e.newText }]);
      }
      for (const [target, changes] of byView) target.dispatch({ changes, userEvent: "input.rename" });
    },
  });
  wanted.set(key, nb.doc.text);
  ensureServer();
  openOnServer(key, nb.doc.text);
}

/** The notebook view closed: the server forgets its virtual document. */
export function notebookLeft() {
  if (!notebook) return;
  const { key, file } = notebook;
  notebook = null;
  virtualDocs.delete(key);
  pythonClosed(key);
  setCodeDiagnostics(file, []);
}

function notebookEdited(index: number, text: string) {
  if (!notebook) return;
  const cells = notebook.cells().map((cell, i) => (i === index ? { ...cell, source: text } : cell));
  notebook.doc = cellDocument(cells);
  edited(notebook.key, notebook.doc.text);
}

/** Splits the virtual document's diagnostics over the cells: underlines in each cell, rows in Problems. */
function showCellDiagnostics(nb: OpenNotebook, found: CodeDiagnostic[]) {
  const perCell = new Map<number, Diagnostic[]>();
  const rows: CodeDiagnostic[] = [];
  for (const d of found) {
    const start = cellOffset(nb, { line: d.line - 1, character: d.col });
    if (!start) continue;
    const end = cellOffset(nb, { line: d.endLine - 1, character: d.endCol });
    const to = end && end.view === start.view ? Math.max(end.at, start.at) : start.view.state.doc.lineAt(start.at).to;
    perCell.set(start.cell, [...(perCell.get(start.cell) ?? []), {
      from: start.at, to, severity: d.severity, message: d.message, source: d.source,
      markClass: d.unnecessary ? "cm-unnecessary" : undefined,
    }]);
    const where = cellAt(nb.doc, d.line - 1)!;
    const endWhere = cellAt(nb.doc, d.endLine - 1);
    rows.push({ ...d, line: where.line + 1, endLine: (endWhere?.line ?? where.line) + 1, cell: where.cell });
  }
  nb.views().forEach((target, i) => target?.dispatch(setDiagnostics(target.state, perCell.get(i) ?? [])));
  setCodeDiagnostics(nb.file, rows);
}

/** Where a notebook cell's positions land in the notebook's virtual document. */
export function cellRef(index: number): DocRef {
  const start = () => notebook?.doc.starts[index] ?? 0;
  return {
    get key() { return notebook?.key ?? ""; },
    at(state, pos) {
      const p = position(state, pos);
      return { line: p.line + start(), character: p.character };
    },
    back(state, p) {
      const line = p.line - start();
      return line < 0 || line >= state.doc.lines ? null : offset(state, { line, character: p.character });
    },
    reveal(_target, p) {
      if (!notebook) return false;
      virtualDocs.get(notebook.key)?.reveal(p);
      return true;
    },
  };
}

/** Language-server features for one notebook cell; `fallback` completes while no server runs. */
export function pythonCellFeatures(index: number, fallback: (context: CompletionContext) => CompletionResult | null): Extension {
  const ref = cellRef(index);
  return [
    ViewPlugin.define(() => ({
      update(u) {
        if (u.docChanged) notebookEdited(index, u.state.doc.toString());
      },
    })),
    autocompletion({ override: [pythonCompletion(ref, fallback)] }),
    serverFeatures(ref),
  ];
}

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
  const ref = fileRef(rel);
  return [sync, autocompletion({ override: [pythonCompletion(ref)] }), serverFeatures(ref)];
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
