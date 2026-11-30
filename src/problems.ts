// Problems: the clickable list in the log panel and the underlines in the editor. Two kinds feed
// it: the last compile (or check) and the Python language server, which reports per file as you type.
import { setDiagnostics, Diagnostic } from "@codemirror/lint";
import { $, current, logEl, logPanel, setLogView } from "./core";
import { Problem } from "./diagnostics";
import { view } from "./editor";
import { ICONS } from "./icons";
import { revealLine } from "./project";
import { renderProblemCount } from "./statusbar";
import { aiReady } from "./ai";

/** One diagnostic from the language server, with its exact range (lines 1-based, columns 0-based). */
export interface CodeDiagnostic {
  line: number;
  col: number;
  endLine: number;
  endCol: number;
  severity: "error" | "warning" | "info" | "hint";
  message: string;
  /** "basedpyright · reportAttributeAccessIssue" */
  source: string;
  /** Unused code: drawn faded rather than underlined. */
  unnecessary?: boolean;
}

let problems: Problem[] = [];
let listTitle = "Compile";
const codeDiagnostics = new Map<string, CodeDiagnostic[]>();

/** Errors and warnings from the language server, as rows of the problem list. */
function codeProblems(): Problem[] {
  const rows: Problem[] = [];
  for (const [file, found] of [...codeDiagnostics].sort(([a], [b]) => a.localeCompare(b))) {
    for (const d of found) {
      if (d.severity !== "error" && d.severity !== "warning") continue;
      rows.push({ file, line: d.line, col: d.col, message: d.message, severity: d.severity, source: d.source });
    }
  }
  return rows;
}

const allProblems = () => [...problems, ...codeProblems()];

export const problemCount = (severity: Problem["severity"]) => allProblems().filter((p) => p.severity === severity).length;

const plural = (n: number, word: string) => `${n} ${word}${n === 1 ? "" : "s"}`;

/** "2 errors, 1 warning" from the last compile, or "" when there is nothing to report. */
export function problemSummary(): string {
  const errors = problems.filter((p) => p.severity === "error").length;
  const warnings = problems.filter((p) => p.severity === "warning").length;
  return [errors && plural(errors, "error"), warnings && plural(warnings, "warning")].filter(Boolean).join(", ");
}

function problemRow(problem: Problem): HTMLElement {
  const row = document.createElement("button");
  row.className = `problem ${problem.severity}`;
  const icon = document.createElement("span");
  icon.className = "problem-icon";
  icon.innerHTML = problem.severity === "error" ? ICONS.error : ICONS.warn;
  const text = document.createElement("span");
  text.className = "problem-text";
  text.textContent = problem.message;
  const note = problem.hint ?? problem.source;
  if (note) {
    const hint = document.createElement("span");
    hint.className = "problem-hint";
    hint.textContent = note;
    text.appendChild(hint);
  }
  const where = document.createElement("span");
  where.className = "problem-where";
  where.textContent = problem.line ? `${problem.file}:${problem.line}` : problem.file;
  row.append(icon, text, where);
  // the model's fix for a compile error, reviewed before it goes in
  if (problem.severity === "error" && problem.line && !problem.source && aiReady()) {
    const fix = document.createElement("span");
    fix.className = "problem-fix";
    fix.textContent = "Fix";
    fix.title = "Ask the AI for a fix, and review it before it goes in";
    fix.setAttribute("role", "button");
    fix.onclick = (e) => {
      e.stopPropagation();
      import("./aiedit").then((m) => m.fixProblem(problem));
    };
    row.append(fix);
  }
  row.title = `${problem.message}${note ? `\n${note}` : ""}\n${where.textContent}`;
  row.onclick = () => revealLine(problem.file, problem.line, problem.col);
  return row;
}

function renderProblems() {
  const code = codeProblems();
  const frag = document.createDocumentFragment();
  for (const problem of problems) frag.appendChild(problemRow(problem));
  if (code.length) {
    const head = document.createElement("div");
    head.className = "problem-group";
    head.textContent = "Python";
    frag.appendChild(head);
    for (const problem of code) frag.appendChild(problemRow(problem));
  }
  if (!problems.length && !code.length) {
    const none = document.createElement("div");
    none.className = "empty";
    none.textContent = listTitle === "Compile" ? "No problems found in the last compile or in open Python files." : "Nothing to fix.";
    frag.appendChild(none);
  }
  $("problems").replaceChildren(frag);
  const count = problems.length + code.length;
  $("log-tab-problems").textContent = count ? `Problems (${count})` : "Problems";
  renderProblemCount();
}

/** Replaces the compile problems. `log` is the raw compiler output, kept behind the Output tab. */
export function setProblems(next: Problem[], log: string, visible: boolean, title = "Compile") {
  problems = next;
  listTitle = title;
  logEl.textContent = log;
  renderProblems();
  $("log-title").textContent = title;
  // With nothing parsed out of a failed compile, the raw output is the only useful thing to show.
  setLogView(problems.length || !log ? "problems" : "output");
  logPanel.hidden = !visible;
  markProblemsInEditor();
}

/** Forgets everything: compile problems and the language server's diagnostics. */
export function clearProblems() {
  problems = [];
  codeDiagnostics.clear();
  renderProblems();
  markProblemsInEditor();
}

/** The language server's latest diagnostics for one file (an empty list clears it). */
export function setCodeDiagnostics(file: string, found: CodeDiagnostic[]) {
  if (found.length) codeDiagnostics.set(file, found);
  else if (!codeDiagnostics.delete(file)) return;
  renderProblems();
  if (file === current) markProblemsInEditor();
}

/** Clears every file's language-server diagnostics (the server stopped). */
export function clearCodeDiagnostics() {
  if (!codeDiagnostics.size) return;
  codeDiagnostics.clear();
  renderProblems();
  markProblemsInEditor();
}

/** Underlines the open file's problems. Call after a compile and whenever a file is opened. */
export function markProblemsInEditor() {
  const doc = view.state.doc;
  const marks: Diagnostic[] = [];
  for (const problem of problems) {
    if (problem.file !== current || problem.line < 1 || problem.line > doc.lines) continue;
    const line = doc.line(problem.line);
    const indent = line.text.length - line.text.trimStart().length;
    marks.push({
      from: Math.min(line.from + indent, line.to),
      to: line.to,
      severity: problem.severity,
      message: problem.hint ? `${problem.message}\n${problem.hint}` : problem.message,
    });
  }
  const at = (line: number, col: number) => {
    const target = doc.line(Math.min(Math.max(line, 1), doc.lines));
    return Math.min(target.from + Math.max(col, 0), target.to);
  };
  for (const d of (current && codeDiagnostics.get(current)) || []) {
    const from = at(d.line, d.col);
    marks.push({
      from,
      to: Math.max(from, at(d.endLine, d.endCol)),
      severity: d.severity,
      message: d.message,
      source: d.source,
      markClass: d.unnecessary ? "cm-unnecessary" : undefined,
    });
  }
  view.dispatch(setDiagnostics(view.state, marks));
}
