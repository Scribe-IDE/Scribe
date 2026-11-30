// Running notebooks and compiling the paper.
import { invoke } from "@tauri-apps/api/core";
import { ask } from "@tauri-apps/plugin-dialog";
import { $, current, describeError, mainFile, NOTEBOOK_SOURCE, root, setStatus, showLog, VIEWABLE } from "./core";
import { explain, parseLog, Problem } from "./diagnostics";
import { view } from "./editor";
import { renderPdf } from "./preview";
import { installLatex } from "./welcome";
import { problemSummary, setProblems } from "./problems";
import { listFiles, save } from "./project";
import { settings } from "./settings";
import { saveSide, sideFocused } from "./split";
import { refreshIndexSoon } from "./texindex";
import { refreshFiles } from "./sidebar";
import { CompileResult, NotebookInfo, RunResult } from "./types";

// ---------- notebooks ----------
export let running = false;

export async function runStaleNotebooks(): Promise<boolean> {
  if (!root) return true;
  const files = await listFiles();
  const pyFiles = files.filter((f) => NOTEBOOK_SOURCE.test(f));

  for (const py of pyFiles) {
    try {
      const info = await invoke<NotebookInfo>("parse_notebook", { root, rel: py });
      if (info.stale.length === 0) continue;

      setStatus(`Running ${py}…`, "busy");
      const res = await invoke<RunResult>("run_notebook", { root, rel: py });
      if (!res.ok) {
        showLog(`Notebook log: ${py}`, res.log);
        setStatus(`${py} failed`, "err");
        return false;
      }
    } catch (e) {
      const why = describeError(e);
      showLog(`Notebook log: ${py}`, why.text);
      setStatus(`Couldn't run ${py}: ${why.message}`, "err");
      return false;
    }
  }

  // ensure scribe-figures.sty exists
  try { await invoke("generate_style", { root }); } catch (_) { /* ok if exists */ }
  return true;
}

export async function runNotebook() {
  if (!root || running) return;
  running = true;
  $<HTMLButtonElement>("btn-run").disabled = true;
  try {
    await save();
    setStatus("Running notebooks…", "busy");

    const files = await listFiles();
    const pyFiles = files.filter((f) => NOTEBOOK_SOURCE.test(f));

    for (const py of pyFiles) {
      try {
        const info = await invoke<NotebookInfo>("parse_notebook", { root, rel: py });
        if (info.figure_ids.length === 0 && info.value_names.length === 0) continue; // produces nothing for the paper

        setStatus(`Running ${py}…`, "busy");
        const res = await invoke<RunResult>("run_notebook", { root, rel: py });
        showLog(`Notebook log: ${py}`, res.log, !res.ok);
        if (!res.ok) {
          setStatus(`${py} failed`, "err");
          return;
        }
      } catch (e) {
        const why = describeError(e);
        showLog(`Notebook log: ${py}`, why.text);
        setStatus(`Couldn't run ${py}: ${why.message}`, "err");
        return;
      }
    }

    try { await invoke("generate_style", { root }); } catch (_) {}
    setStatus("Notebooks ran", "ok");
    refreshIndexSoon();
    await refreshFiles();
  } finally {
    running = false;
    $<HTMLButtonElement>("btn-run").disabled = false;
  }
}

// ---------- compile + preview ----------
export let compiling = false;

/** Problems from a log, with plain-words hints; brace errors also say where the open { is. */
async function problemsFrom(log: string): Promise<Problem[]> {
  const found = parseLog(log, mainFile);
  const texts = new Map<string, string>();
  for (const file of new Set(found.map((p) => p.file))) {
    const text = file === current && !$("editor").hidden ? view.state.doc.toString() : await invoke<string>("read_file", { root, rel: file }).catch(() => "");
    texts.set(file, text);
  }
  return explain(found, (file) => texts.get(file) ?? null);
}

let typingTimer: number | null = null;

/** Compile as you type: after a pause in typing in a .tex file, save and compile quietly. */
export function compileSoon() {
  if (!settings.compileOnType || !root || !current?.endsWith(".tex")) return;
  if (typingTimer) clearTimeout(typingTimer);
  typingTimer = window.setTimeout(function again() {
    if (compiling) {
      typingTimer = window.setTimeout(again, 800); // wait for the compile in progress
      return;
    }
    typingTimer = null;
    compile({ quiet: true });
  }, 1500);
}

/** `quiet`: a compile nobody asked for (while typing) doesn't open the log on failure. */
export async function compile({ quiet = false } = {}) {
  if (!root || compiling) return;
  compiling = true;
  $<HTMLButtonElement>("btn-compile").disabled = true;
  $("pdf-pane").classList.add("busy"); // the preview shows that it is about to be replaced
  try {
    await save();
    await saveSide(); // the side pane may hold part of the paper

    // auto-run stale notebooks before compiling
    if (!(await runStaleNotebooks())) return;

    setStatus(`Compiling ${mainFile}…`, "busy");
    const res = await invoke<CompileResult>("compile", { root, main: mainFile });
    // The parsed problems lead; the raw log stays one tab away.
    setProblems(await problemsFrom(res.log), res.log, !res.ok && !quiet);
    const summary = problemSummary();
    if (res.ok && res.pdf) {
      await renderPdf(res.pdf);
      setStatus(`Compiled with ${res.engine}${summary ? ` · ${summary}` : ""}`, "ok");
      refreshFiles();
    } else {
      setStatus(summary ? `Compile failed: ${summary}` : `Compile failed (${res.engine}). The Output tab has the log.`, "err");
    }
  } catch (e) {
    const why = describeError(e);
    showLog("Compile", why.text);
    setStatus(why.message, "err");
    // No TeX at all: offer to install it rather than leave the user with an error.
    if (why.code === "no-tex") {
      const yes = await ask("Scribe needs LaTeX to compile papers, and none was found on this computer.\n\nInstall Tectonic now? It is about 20 MB, and fetches the packages a paper needs as it compiles.", {
        title: "Install LaTeX",
        okLabel: "Install",
      });
      if (yes) await installLatex();
    }
  } finally {
    refreshIndexSoon(); // notebooks may have produced new figures or values
    $("pdf-pane").classList.remove("busy");
    compiling = false;
    $<HTMLButtonElement>("btn-compile").disabled = false;
  }
}

/** What ⌘S does: save, then compile if the project is set to compile on save. */
export async function saveFile() {
  if (sideFocused()) await saveSide();
  else await save();
  if (settings.compileOnSave && root && current && !VIEWABLE.test(current)) await compile();
}
