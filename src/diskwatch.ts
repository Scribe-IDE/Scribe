// Files changed on disk by another program while they are open here: git, a script, or Claude
// editing the project over MCP (`scribe --mcp`). The open files are checked when the window gets
// focus and every few seconds while it has it. A file without unsaved edits takes the new text in
// place (only the part that changed, so the cursor stays and Undo brings the old text back); a
// file with unsaved edits asks which version to keep.
import { invoke } from "@tauri-apps/api/core";
import { ask } from "@tauri-apps/plugin-dialog";
import { EditorView } from "@codemirror/view";
import { assignDirty, current, dirty, renderCrumb, root, setStatus } from "./core";
import { view } from "./editor";
import { isNotebook } from "./notebook";
import { openFile } from "./project";
import { sideFile, sideHasChanges, sideReloaded, sideView } from "./split";

type Stamp = [number, number] | null;

/** Each open file's stamp and text when we last knew what was on disk (opened, saved, reloaded). */
const known = new Map<string, { stamp: string; text: string }>();
const key = (stamp: Stamp) => (stamp ? stamp.join(":") : "gone");
let checking = false;
/** A file the user chose to keep their version of: not asked again until it changes once more. */
const declined = new Map<string, string>();

/** Replaces only the stretch that differs, so the cursor and the rest of the text stay put. */
function takeText(target: EditorView, text: string) {
  const old = target.state.doc.toString();
  if (old === text) return;
  let start = 0;
  while (start < old.length && start < text.length && old[start] === text[start]) start++;
  let endOld = old.length;
  let endNew = text.length;
  while (endOld > start && endNew > start && old[endOld - 1] === text[endNew - 1]) {
    endOld--;
    endNew--;
  }
  target.dispatch({ changes: { from: start, to: endOld, insert: text.slice(start, endNew) }, userEvent: "input.reload" });
}

async function check(rel: string, target: EditorView | null, unsaved: () => boolean, saved: () => void, stamp: Stamp) {
  const now = key(stamp);
  const was = known.get(rel);
  if (was?.stamp === now) return;
  if (!stamp) return; // deleted or moved: the file list notices, and saving would bring it back
  let text: string;
  try {
    text = await invoke<string>("read_file", { root, rel });
  } catch {
    return;
  }
  // The same text touched again, or what the editor already shows: nothing came from outside.
  if (was?.text === text || (target && target.state.doc.toString() === text)) {
    known.set(rel, { stamp: now, text });
    return;
  }
  // First look at a file that changed between opening and now: take it if nothing is unsaved.
  if (!was) {
    if (target && !unsaved()) {
      takeText(target, text);
      saved();
    }
    known.set(rel, { stamp: now, text });
    return;
  }
  if (!unsaved()) {
    if (target) takeText(target, text);
    else if (rel === current) await openFile(rel); // a notebook shown as cells
    saved();
    known.set(rel, { stamp: now, text });
    setStatus(`${rel} changed on disk and was reloaded`, "ok");
    return;
  }
  if (declined.get(rel) === now) return;
  const reload = await ask(`${rel} was changed by another program while you have unsaved edits in it.\n\nLoad the version on disk? Your unsaved edits will be replaced.`, {
    title: "Changed on disk",
    okLabel: "Load from disk",
    cancelLabel: "Keep mine",
  });
  if (reload) {
    if (target) takeText(target, text);
    else if (rel === current) await openFile(rel);
    saved();
    known.set(rel, { stamp: now, text });
  } else {
    declined.set(rel, now); // saving later writes their version over it, as they chose
  }
}

/** Scribe itself just wrote `rel` with `text`: that is what disk holds now, not someone else's change. */
export async function noteWritten(rel: string, text: string) {
  if (!root) return;
  const [stamp] = await invoke<Stamp[]>("file_stamps", { root, rels: [rel] }).catch(() => [null]);
  known.set(rel, { stamp: key(stamp), text });
}

/** Looks at the open files once. */
export async function checkDisk() {
  if (!root || checking) return;
  checking = true;
  try {
    const open: { rel: string; target: EditorView | null; unsaved: () => boolean; saved: () => void }[] = [];
    if (current && !/\.(pdf|png|jpe?g|gif|svg|csv|tsv)$/i.test(current)) {
      open.push({
        rel: current,
        target: isNotebook() ? null : view,
        unsaved: () => dirty,
        saved: () => { assignDirty(false); renderCrumb(); },
      });
    }
    if (sideFile && sideView) open.push({ rel: sideFile, target: sideView, unsaved: sideHasChanges, saved: sideReloaded });
    if (!open.length) return;
    const stamps = await invoke<Stamp[]>("file_stamps", { root, rels: open.map((o) => o.rel) });
    for (const [i, file] of open.entries()) {
      // the file on show may have changed while we waited
      if (file.rel !== current && file.rel !== sideFile) continue;
      await check(file.rel, file.target, file.unsaved, file.saved, stamps[i]);
    }
  } finally {
    checking = false;
  }
}

/** Forget what was known about the files (another project opened). */
export function resetDiskWatch() {
  known.clear();
  declined.clear();
}

window.addEventListener("focus", () => { checkDisk(); });
window.setInterval(() => {
  if (document.hasFocus()) checkDisk();
}, 3000);
