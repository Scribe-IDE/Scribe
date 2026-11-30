// Settings > Python > Interpreter: which Python this project runs (python.rs finds it: the
// project setting, else .venv / venv / env, else an activated environment, else PATH).
// Changing it restarts the kernel and the language server, so everything uses the new one.
import { invoke } from "@tauri-apps/api/core";
import { open } from "@tauri-apps/plugin-dialog";
import { $, describeError, isMac, root, setStatus } from "./core";

export interface PythonInfo { path: string; version: string; source: string; }

const FROM: Record<string, string> = { setting: "chosen for this project", PATH: "from PATH", conda: "conda environment", VIRTUAL_ENV: "activated environment" };

/** The project's Python, or null (with the reason shown in Settings) when there is none. */
export async function pythonInfo(refresh = false): Promise<PythonInfo | null> {
  if (!root) return null;
  try {
    return await invoke<PythonInfo>("python_info", { root, refresh });
  } catch (e) {
    const why = describeError(e);
    $("python-info").textContent = why.message;
    $("python-info").title = why.text;
    return null;
  }
}

export async function renderPython(refresh = false) {
  const el = $("python-info");
  if (!root) {
    el.textContent = "Open a project to see its Python";
    return;
  }
  el.textContent = "Looking…";
  const info = await pythonInfo(refresh);
  if (!info) return;
  const from = FROM[info.source] ?? `from ${info.source}`;
  el.textContent = `Python ${info.version} · ${from}`;
  el.title = info.path;
}

/** The interpreter setting changed: the kernel and the language server start again with it. */
async function interpreterChanged(value: string) {
  const [{ updateSettings }, { stopKernel }, { restartLanguageServer }] = await Promise.all([
    import("./settings"), import("./notebook"), import("./lsp"),
  ]);
  updateSettings({ python: value });
  await stopKernel();
  await renderPython(true);
  await restartLanguageServer();
}

$("python-choose").addEventListener("click", async () => {
  if (!root) return;
  const picked = await open({
    title: "Choose the Python for this project",
    defaultPath: root,
    multiple: false,
    directory: false,
    filters: isMac || !navigator.userAgent.includes("Windows") ? [] : [{ name: "Python", extensions: ["exe"] }],
  });
  if (typeof picked !== "string") return;
  // inside the project it is kept relative, so the setting still works when the folder moves
  const inside = picked.startsWith(root + "/") || picked.startsWith(root + "\\");
  await interpreterChanged(inside ? picked.slice(root.length + 1) : picked);
  setStatus("The kernel and the language server now use this Python", "ok");
});

$("python-detect").addEventListener("click", async () => {
  await interpreterChanged("");
});
