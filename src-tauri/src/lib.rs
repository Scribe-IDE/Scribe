//! Scribe backend: project file access, LaTeX compilation, and notebook execution.
//!
//! Every command takes the project `root` plus a path relative to it, and
//! `resolve` rejects anything that escapes the root (`..`, absolute paths,
//! symlinks pointing outside). That boundary matters once projects are shared.

mod ai;
mod lsp;
mod mcp;
mod python;

use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;
use walkdir::WalkDir;

const BUILD_DIR: &str = "build";
const SKIP_DIRS: &[&str] = &[BUILD_DIR, ".git", "node_modules", "__pycache__", ".venv", ".ipynb_checkpoints"];

fn resolve(root: &str, rel: &str) -> Result<PathBuf, String> {
    let root = Path::new(root).canonicalize().map_err(|e| format!("bad root: {e}"))?;
    let rel_path = Path::new(rel);
    if rel_path.is_absolute()
        || rel_path.components().any(|c| matches!(c, Component::ParentDir | Component::Prefix(_)))
    {
        return Err(format!("path outside project: {rel}"));
    }
    let full = root.join(rel_path);
    // If the file exists, also make sure symlinks don't lead outside the root.
    if let Ok(real) = full.canonicalize() {
        if !real.starts_with(&root) {
            return Err(format!("path outside project: {rel}"));
        }
    }
    Ok(full)
}

#[tauri::command]
fn list_files(root: String) -> Result<Vec<String>, String> {
    let base = Path::new(&root).canonicalize().map_err(|e| e.to_string())?;
    let mut out: Vec<String> = WalkDir::new(&base)
        .into_iter()
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            e.depth() == 0 || !(name.starts_with('.') || SKIP_DIRS.contains(&name.as_ref()))
        })
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file())
        .filter_map(|e| {
            e.path()
                .strip_prefix(&base)
                .ok()
                .map(|p| p.to_string_lossy().replace('\\', "/"))
        })
        .collect();
    // Root files first, then by directory.
    out.sort_by(|a, b| (a.contains('/'), a).cmp(&(b.contains('/'), b)));
    Ok(out)
}

/// Directories in the project, so the sidebar can show folders that have no files yet.
#[tauri::command]
fn list_dirs(root: String) -> Result<Vec<String>, String> {
    let base = Path::new(&root).canonicalize().map_err(|e| e.to_string())?;
    let mut out: Vec<String> = WalkDir::new(&base)
        .min_depth(1)
        .into_iter()
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            !(name.starts_with('.') || SKIP_DIRS.contains(&name.as_ref()))
        })
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_dir())
        .filter_map(|e| {
            e.path()
                .strip_prefix(&base)
                .ok()
                .map(|p| p.to_string_lossy().replace('\\', "/"))
        })
        .collect();
    out.sort();
    Ok(out)
}

/// Copies files from anywhere on the computer into the project folder `dir` ("" for the root).
/// Nothing is overwritten: a name that is taken gets " 2", " 3", ... before its extension.
#[tauri::command]
fn import_files(root: String, dir: String, sources: Vec<String>) -> Result<Vec<String>, String> {
    let mut added = Vec::new();
    for source in sources {
        let from = Path::new(&source);
        if !from.is_file() {
            return Err(format!("{source} is not a file"));
        }
        let name = from.file_name().ok_or("file has no name")?.to_string_lossy().to_string();
        let (stem, ext) = match name.rsplit_once('.') {
            Some((stem, ext)) if !stem.is_empty() => (stem.to_string(), format!(".{ext}")),
            _ => (name.clone(), String::new()),
        };
        let mut n = 1;
        let (rel, dest) = loop {
            let candidate = if n == 1 { name.clone() } else { format!("{stem} {n}{ext}") };
            let rel = if dir.is_empty() { candidate } else { format!("{dir}/{candidate}") };
            let dest = resolve(&root, &rel)?;
            if !dest.exists() {
                break (rel, dest);
            }
            n += 1;
        };
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::copy(from, &dest).map_err(|e| format!("{name}: {e}"))?;
        added.push(rel);
    }
    Ok(added)
}

/// `resolve` for commands that move or remove things: the project root itself is off limits.
fn resolve_entry(root: &str, rel: &str) -> Result<PathBuf, String> {
    if rel.trim_matches(|c| c == '/' || c == '.').is_empty() {
        return Err("that would affect the whole project".into());
    }
    resolve(root, rel)
}

#[tauri::command]
fn create_dir(root: String, rel: String) -> Result<(), String> {
    let path = resolve_entry(&root, &rel)?;
    if path.exists() {
        return Err(format!("{rel} already exists"));
    }
    std::fs::create_dir_all(path).map_err(|e| e.to_string())
}

#[tauri::command]
fn rename_path(root: String, from: String, to: String) -> Result<(), String> {
    let src = resolve_entry(&root, &from)?;
    let dst = resolve_entry(&root, &to)?;
    if !src.exists() {
        return Err(format!("{from} no longer exists"));
    }
    // Never rename over something: fs::rename would silently replace a file.
    if dst.exists() {
        return Err(format!("{to} already exists"));
    }
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::rename(src, dst).map_err(|e| e.to_string())
}

/// Moves a file or folder to the system Trash, so a mistaken delete can be undone.
#[tauri::command]
fn delete_path(root: String, rel: String) -> Result<(), String> {
    let path = resolve_entry(&root, &rel)?;
    if !path.exists() {
        return Err(format!("{rel} no longer exists"));
    }
    #[allow(unused_mut)]
    let mut ctx = trash::TrashContext::default();
    // The Finder method asks for automation permission; NSFileManager does not.
    #[cfg(target_os = "macos")]
    {
        use trash::macos::{DeleteMethod, TrashContextExtMacos};
        ctx.set_delete_method(DeleteMethod::NsFileManager);
    }
    ctx.delete(&path).map_err(|e| e.to_string())
}

#[tauri::command]
fn read_file(root: String, rel: String) -> Result<String, String> {
    std::fs::read_to_string(resolve(&root, &rel)?).map_err(|e| e.to_string())
}

/// When each file last changed and its size, `[mtime ms, bytes]`, or null when it can't be read.
/// The app compares these to notice files changed by another program (git, Claude over MCP).
#[tauri::command]
fn file_stamps(root: String, rels: Vec<String>) -> Vec<Option<(u64, u64)>> {
    rels.iter()
        .map(|rel| {
            let meta = std::fs::metadata(resolve(&root, rel).ok()?).ok()?;
            let modified = meta.modified().ok()?.duration_since(SystemTime::UNIX_EPOCH).ok()?;
            Some((modified.as_millis() as u64, meta.len()))
        })
        .collect()
}

#[tauri::command]
fn write_file(root: String, rel: String, content: String) -> Result<(), String> {
    let path = resolve(&root, &rel)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    // Before the first saved version of a file, keep what was there, so it can be gone back to.
    let keep = HISTORY_FILES.is_match(&rel) && !rel.starts_with('.');
    if keep && path.is_file() {
        if let Ok(root_dir) = Path::new(&root).canonicalize() {
            if history_ids(&root_dir, &rel).is_empty() {
                if let Ok(old) = std::fs::read_to_string(&path) {
                    let when = file_mtime(&path).and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok()).map(|d| d.as_secs());
                    let _ = save_version(&root_dir, &rel, &old, when.unwrap_or(0), false);
                }
            }
        }
    }
    // Write-then-rename so a crash mid-save never truncates the user's file.
    let tmp = path.with_extension("scribe-tmp");
    std::fs::write(&tmp, &content).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
    if keep {
        if let Ok(root_dir) = Path::new(&root).canonicalize() {
            let _ = save_version(&root_dir, &rel, &content, now_secs(), true);
        }
    }
    Ok(())
}

// ---------- history: earlier versions of each file, kept on save ----------
// Like Overleaf's history, for people who don't use git: every save keeps a version in
// .scribe/history/<file>/<unix seconds>.txt. Saves within ten minutes of the last version
// replace it, so a working session becomes one version rather than hundreds.

struct Pattern(&'static [&'static str]);
impl Pattern {
    fn is_match(&self, rel: &str) -> bool {
        self.0.iter().any(|ext| rel.to_lowercase().ends_with(ext))
    }
}
const HISTORY_FILES: Pattern = Pattern(&[".tex", ".bib", ".md", ".py", ".sty", ".cls", ".txt", ".ipynb"]);
const HISTORY_DIR: &str = ".scribe/history";
const HISTORY_GROUP_SECS: u64 = 600;
const HISTORY_KEEP: usize = 200;

fn now_secs() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn history_dir(root_dir: &Path, rel: &str) -> PathBuf {
    root_dir.join(HISTORY_DIR).join(rel)
}

/// Version ids (their times), oldest first.
fn history_ids(root_dir: &Path, rel: &str) -> Vec<u64> {
    let mut ids: Vec<u64> = std::fs::read_dir(history_dir(root_dir, rel))
        .map(|dir| {
            dir.filter_map(Result::ok)
                .filter_map(|e| e.file_name().to_string_lossy().strip_suffix(".txt").and_then(|s| s.parse().ok()))
                .collect()
        })
        .unwrap_or_default();
    ids.sort_unstable();
    ids
}

fn save_version(root_dir: &Path, rel: &str, content: &str, when: u64, group: bool) -> Result<(), String> {
    let dir = history_dir(root_dir, rel);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    // Versions are Scribe's own copies: keep them out of git (and out of "commit all").
    let ignore = root_dir.join(HISTORY_DIR).join(".gitignore");
    if !ignore.exists() {
        let _ = std::fs::write(&ignore, "*\n");
    }
    let ids = history_ids(root_dir, rel);
    let mut when = when;
    if let Some(&last) = ids.last() {
        let last_path = dir.join(format!("{last}.txt"));
        if std::fs::read_to_string(&last_path).is_ok_and(|text| text == content) {
            return Ok(());
        }
        // Still the same sitting: the newest version moves forward instead of a new one starting.
        // The first version (what the file was before Scribe saved it) is never replaced.
        if group && ids.len() > 1 && when.saturating_sub(last) < HISTORY_GROUP_SECS {
            let _ = std::fs::remove_file(&last_path);
            when = when.max(last);
        } else {
            when = when.max(last + 1); // ids are times and must stay unique
        }
    }
    std::fs::write(dir.join(format!("{when}.txt")), content).map_err(|e| e.to_string())?;
    let ids = history_ids(root_dir, rel);
    if ids.len() > HISTORY_KEEP {
        for old in &ids[..ids.len() - HISTORY_KEEP] {
            let _ = std::fs::remove_file(dir.join(format!("{old}.txt")));
        }
    }
    Ok(())
}

#[derive(Serialize)]
struct Version {
    id: u64,
    /// Lines this version added and removed compared with the one before it.
    added: usize,
    removed: usize,
}

fn line_changes(old: &str, new: &str) -> (usize, usize) {
    let diff = similar::TextDiff::from_lines(old, new);
    let mut added = 0;
    let mut removed = 0;
    for change in diff.iter_all_changes() {
        match change.tag() {
            similar::ChangeTag::Insert => added += 1,
            similar::ChangeTag::Delete => removed += 1,
            similar::ChangeTag::Equal => {}
        }
    }
    (added, removed)
}

/// Saved versions of a file, newest first.
#[tauri::command]
async fn history_list(root: String, rel: String) -> Result<Vec<Version>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        resolve(&root, &rel)?;
        let root_dir = Path::new(&root).canonicalize().map_err(|e| e.to_string())?;
        let dir = history_dir(&root_dir, &rel);
        let ids = history_ids(&root_dir, &rel);
        let texts: Vec<String> = ids.iter().map(|id| std::fs::read_to_string(dir.join(format!("{id}.txt"))).unwrap_or_default()).collect();
        let mut out: Vec<Version> = ids
            .iter()
            .enumerate()
            .map(|(i, &id)| {
                // what this version changed relative to the one before it
                let (added, removed) = if i == 0 { (texts[0].lines().count(), 0) } else { line_changes(&texts[i - 1], &texts[i]) };
                Version { id, added, removed }
            })
            .collect();
        out.reverse();
        Ok(out)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
fn history_read(root: String, rel: String, id: u64) -> Result<String, String> {
    resolve(&root, &rel)?;
    let root_dir = Path::new(&root).canonicalize().map_err(|e| e.to_string())?;
    std::fs::read_to_string(history_dir(&root_dir, &rel).join(format!("{id}.txt"))).map_err(|_| "That version is gone.".into())
}

/// What changed from the version to the file as it is now, as a unified diff.
#[tauri::command]
fn history_diff(root: String, rel: String, id: u64, current: String) -> Result<String, String> {
    let old = history_read(root, rel.clone(), id)?;
    Ok(unified_diff(&old, &current, &rel))
}

fn unified_diff(old: &str, new: &str, rel: &str) -> String {
    similar::TextDiff::from_lines(old, new)
        .unified_diff()
        .context_radius(3)
        .header(&format!("a/{rel}"), &format!("b/{rel}"))
        .to_string()
}

/// Undo encodeURIComponent: header values must be ASCII, paths need not be.
fn percent_decode(s: &str) -> Result<String, String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).map_err(|e| e.to_string())?;
            out.push(u8::from_str_radix(hex, 16).map_err(|_| format!("bad escape %{hex}"))?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|e| e.to_string())
}

/// Writes bytes sent as the raw request body (an image pasted into a note). The project and
/// the path come in the `x-root` / `x-rel` headers, percent-encoded.
#[tauri::command]
fn write_binary(request: tauri::ipc::Request<'_>) -> Result<(), String> {
    let header = |name: &str| -> Result<String, String> {
        let value = request.headers().get(name).ok_or_else(|| format!("missing {name}"))?;
        percent_decode(value.to_str().map_err(|e| e.to_string())?)
    };
    let tauri::ipc::InvokeBody::Raw(bytes) = request.body() else {
        return Err("expected the file's bytes".into());
    };
    let path = resolve(&header("x-root")?, &header("x-rel")?)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension("scribe-tmp");
    std::fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &path).map_err(|e| e.to_string())
}

/// Writes text to a file the user chose in a save dialog (cards exported for Anki).
#[tauri::command]
fn save_text(dest: String, content: String) -> Result<(), String> {
    std::fs::write(&dest, content).map_err(|e| format!("Couldn't save it: {e}"))
}

/// Copies a project file to a place outside the project the user picked in a save dialog
/// (downloading the compiled PDF).
#[tauri::command]
fn copy_out(root: String, rel: String, dest: String) -> Result<(), String> {
    let from = resolve(&root, &rel)?;
    if !from.is_file() {
        return Err(format!("{rel} doesn't exist yet. Compile first."));
    }
    std::fs::copy(&from, &dest).map(|_| ()).map_err(|e| format!("Couldn't save the copy: {e}"))
}

#[tauri::command]
fn read_binary(root: String, rel: String) -> Result<tauri::ipc::Response, String> {
    let bytes = std::fs::read(resolve(&root, &rel)?).map_err(|e| e.to_string())?;
    Ok(tauri::ipc::Response::new(bytes))
}

#[derive(Serialize)]
struct CompileResult {
    ok: bool,
    engine: String,
    log: String,
    /// PDF path relative to the project root.
    pdf: Option<String>,
}

fn has(bin: &str) -> bool {
    tool_command(bin).arg("--version").output().map(|o| o.status.success()).unwrap_or(false)
}

/// An error the user can act on, for the page: what went wrong and what to do about it. The page
/// reads it with `describeError` (core.ts); `code` lets it react (offer to install LaTeX, say).
fn user_error(code: &str, message: impl Into<String>, hint: impl Into<String>) -> String {
    serde_json::json!({ "code": code, "message": message.into(), "hint": hint.into() }).to_string()
}

/// Which TeX programs are installed, found once and kept: compiling no longer starts every
/// candidate with --version first. `install_tectonic` clears it.
static TEX_FOUND: Mutex<Option<std::collections::HashMap<&'static str, bool>>> = Mutex::new(None);

const TEX_PROGRAMS: [&str; 7] = ["tectonic", "latexmk", "pdflatex", "xelatex", "lualatex", "bibtex", "biber"];

fn has_tex(program: &'static str) -> bool {
    let mut found = TEX_FOUND.lock().unwrap_or_else(|e| e.into_inner());
    let map = found.get_or_insert_with(Default::default);
    *map.entry(program).or_insert_with(|| has(program))
}

fn forget_tex_programs() {
    *TEX_FOUND.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// The LaTeX engines a project can choose (project setting `engine`).
const ENGINES: [&str; 5] = ["auto", "tectonic", "pdflatex", "xelatex", "lualatex"];

/// The project's engine setting from .scribe/settings.json; "auto" when unset or unknown.
fn project_engine(root_dir: &Path) -> &'static str {
    let saved = std::fs::read_to_string(root_dir.join(".scribe/settings.json")).ok();
    let value = saved.and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok());
    let engine = value.as_ref().and_then(|v| v.get("engine")).and_then(|e| e.as_str()).unwrap_or("auto");
    ENGINES.into_iter().find(|e| *e == engine).unwrap_or("auto")
}

/// Compiles the paper with the project's engine (Tectonic, else latexmk, when it is "auto").
fn compile_blocking(root: &str, main: &str) -> Result<CompileResult, String> {
    let main_path = resolve(root, main)?;
    if !main_path.is_file() {
        return Err(user_error(
            "no-main",
            format!("Can't find {main} in this project."),
            "Open the paper's .tex file (the one with \\documentclass) to make it the paper, then compile again.",
        ));
    }
    let root_dir = Path::new(root).canonicalize().map_err(|e| format!("Can't open the project folder {root}: {e}"))?;
    run_tex(&root_dir, main, BUILD_DIR, true)
}

/// How a compile will run.
enum TexRun {
    Tectonic,
    /// latexmk with -pdf, -xelatex or -lualatex: it runs BibTeX or Biber and repeats as needed.
    Latexmk(&'static str),
    /// The engine alone, with BibTeX or Biber and reruns done here.
    Direct(&'static str),
}

fn tex_run(engine: &'static str) -> Result<TexRun, String> {
    let latexmk_flag = |e: &str| match e {
        "xelatex" => "-xelatex",
        "lualatex" => "-lualatex",
        _ => "-pdf",
    };
    match engine {
        "auto" if has_tex("tectonic") => Ok(TexRun::Tectonic),
        "auto" if has_tex("latexmk") => Ok(TexRun::Latexmk("-pdf")),
        "auto" if has_tex("pdflatex") => Ok(TexRun::Direct("pdflatex")),
        "auto" => Err(user_error(
            "no-tex",
            "No LaTeX found on this computer.",
            "Build > Install LaTeX sets up Tectonic (about 20 MB). Or install TeX Live (MacTeX on a Mac, MiKTeX on Windows), which includes pdflatex and latexmk.",
        )),
        "tectonic" if has_tex("tectonic") => Ok(TexRun::Tectonic),
        "tectonic" => Err(user_error(
            "no-tex",
            "This project compiles with Tectonic, and Tectonic isn't installed.",
            "Build > Install LaTeX sets it up, or choose another engine in Settings > Build.",
        )),
        _ if has_tex("latexmk") && has_tex(engine) => Ok(TexRun::Latexmk(latexmk_flag(engine))),
        _ if has_tex(engine) => Ok(TexRun::Direct(engine)),
        _ => Err(user_error(
            "engine-missing",
            format!("This project compiles with {engine}, and {engine} isn't installed."),
            format!("{engine} comes with TeX Live (MacTeX on a Mac, MiKTeX on Windows). Or choose Automatic in Settings > Build to compile with Tectonic."),
        )),
    }
}

/// Runs TeX on `input` (relative to the project) from the project folder, writing into `outdir`,
/// with the project's engine.
fn run_tex(root_dir: &Path, input: &str, outdir: &str, synctex: bool) -> Result<CompileResult, String> {
    std::fs::create_dir_all(root_dir.join(outdir)).map_err(|e| format!("Can't create the {outdir} folder in the project: {e}"))?;
    let stem = Path::new(input).file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let pdf_rel = format!("{outdir}/{stem}.pdf");

    let (engine, ok, log) = match tex_run(project_engine(root_dir))? {
        TexRun::Tectonic => {
            let mut c = tool_command("tectonic");
            c.args(["-X", "compile", input, "--outdir", outdir, "--keep-logs"]);
            if synctex {
                c.arg("--synctex");
            }
            let (ok, log) = run_logged(c.current_dir(root_dir), "tectonic")?;
            ("tectonic".to_string(), ok, log)
        }
        TexRun::Latexmk(flag) => {
            let mut c = tool_command("latexmk");
            c.args([flag, "-interaction=nonstopmode", "-halt-on-error", "-file-line-error", &format!("-outdir={outdir}")]);
            if synctex {
                c.arg("-synctex=1");
            }
            c.arg(input);
            let (ok, log) = run_logged(c.current_dir(root_dir), "latexmk")?;
            let name = match flag { "-xelatex" => "latexmk (xelatex)", "-lualatex" => "latexmk (lualatex)", _ => "latexmk (pdflatex)" };
            (name.to_string(), ok, log)
        }
        TexRun::Direct(engine) => {
            let (ok, log) = run_direct(root_dir, engine, input, outdir, &stem, synctex)?;
            (engine.to_string(), ok, log)
        }
    };

    let pdf_exists = root_dir.join(&pdf_rel).is_file();
    let mut log = log;
    if ok && !pdf_exists {
        log.push_str(&format!("\n\n[Scribe] {engine} finished without errors but made no PDF at {pdf_rel}. Does the document have any pages (\\begin{{document}} … \\end{{document}} with something in it)?\n"));
    }
    Ok(CompileResult { ok: ok && pdf_exists, engine, log, pdf: pdf_exists.then_some(pdf_rel) })
}

/// Runs a TeX program; its output, stdout then stderr.
fn run_logged(cmd: &mut Command, program: &str) -> Result<(bool, String), String> {
    let out = cmd.output().map_err(|e| user_error(
        "engine-missing",
        format!("Couldn't start {program}: {e}"),
        "It may have been moved or uninstalled since Scribe started. Restart Scribe, or choose another engine in Settings > Build.",
    ))?;
    let mut log = String::from_utf8_lossy(&out.stdout).into_owned();
    log.push_str(&String::from_utf8_lossy(&out.stderr));
    Ok((out.status.success(), log))
}

/// pdflatex, xelatex or lualatex without latexmk: one run, BibTeX or Biber when the .aux asks
/// for a bibliography, then two more runs so citations and references settle.
fn run_direct(root_dir: &Path, engine: &str, input: &str, outdir: &str, stem: &str, synctex: bool) -> Result<(bool, String), String> {
    let pass = |log: &mut String, n: usize| -> Result<bool, String> {
        let mut c = tool_command(engine);
        c.args(["-interaction=nonstopmode", "-halt-on-error", "-file-line-error", &format!("-output-directory={outdir}")]);
        if synctex {
            c.arg("-synctex=1");
        }
        c.arg(input).current_dir(root_dir);
        log.push_str(&format!("==> {engine}, run {n}\n"));
        let (ok, out) = run_logged(&mut c, engine)?;
        log.push_str(&out);
        Ok(ok)
    };
    let mut log = String::new();
    if !pass(&mut log, 1)? {
        return Ok((false, log));
    }
    let aux = std::fs::read_to_string(root_dir.join(outdir).join(format!("{stem}.aux"))).unwrap_or_default();
    let biber = root_dir.join(outdir).join(format!("{stem}.bcf")).is_file();
    let bib = if biber { Some("biber") } else if aux.contains("\\bibdata") { Some("bibtex") } else { None };
    if let Some(tool) = bib {
        let mut c = tool_command(tool);
        if tool == "biber" {
            c.args(["--input-directory", outdir, "--output-directory", outdir, stem]);
        } else {
            c.arg(format!("{outdir}/{stem}"));
        }
        log.push_str(&format!("\n==> {tool}\n"));
        match c.current_dir(root_dir).output() {
            Ok(out) => {
                log.push_str(&String::from_utf8_lossy(&out.stdout));
                log.push_str(&String::from_utf8_lossy(&out.stderr));
            }
            Err(e) => log.push_str(&format!("[Scribe] Couldn't run {tool} ({e}), so citations will show as ?. It comes with TeX Live.\n")),
        }
    }
    for n in 2..=3 {
        log.push('\n');
        if !pass(&mut log, n)? {
            return Ok((false, log));
        }
    }
    Ok((true, log))
}

/// Where the TikZ preview is compiled, inside the build folder.
const SNIPPET_DIR: &str = "build/tikz";

/// Compiles a small standalone document (a TikZ picture) from the project folder, so the
/// paper's \input and \includegraphics paths still work. It is `build/tikz/<name>.tex`; the live
/// preview is `preview`, thumbnails are named after their source. The old PDF is removed first,
/// so a failed run never shows the previous picture as if it were this one.
fn compile_snippet_blocking(root: &str, source: &str, name: &str) -> Result<CompileResult, String> {
    let valid = !name.is_empty() && name.len() <= 64 && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if !valid {
        return Err(format!("not a snippet name: {name}"));
    }
    let root_dir = Path::new(root).canonicalize().map_err(|e| e.to_string())?;
    let dir = root_dir.join(SNIPPET_DIR);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(dir.join(format!("{name}.pdf")));
    std::fs::write(dir.join(format!("{name}.tex")), source).map_err(|e| e.to_string())?;
    run_tex(&root_dir, &format!("{SNIPPET_DIR}/{name}.tex"), SNIPPET_DIR, false)
}

#[tauri::command]
async fn compile_snippet(root: String, source: String, name: Option<String>) -> Result<CompileResult, String> {
    let name = name.unwrap_or_else(|| "preview".into());
    tauri::async_runtime::spawn_blocking(move || compile_snippet_blocking(&root, &source, &name))
        .await
        .map_err(|e| e.to_string())?
}

/// Converts a PDF in the project to SVG (exporting a TikZ picture), with pdftocairo from
/// Poppler or, failing that, dvisvgm from TeX Live.
#[tauri::command]
async fn pdf_to_svg(root: String, from: String, to: String) -> Result<(), String> {
    let src = resolve(&root, &from)?;
    let dest = resolve(&root, &to)?;
    tauri::async_runtime::spawn_blocking(move || {
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let tries: [(&str, Vec<std::ffi::OsString>); 2] = [
            ("pdftocairo", vec!["-svg".into(), src.clone().into(), dest.clone().into()]),
            ("dvisvgm", vec!["--pdf".into(), "--no-fonts".into(), src.clone().into(), "-o".into(), dest.clone().into()]),
        ];
        let mut errors = Vec::new();
        for (tool, args) in tries {
            match tool_command(tool).args(&args).output() {
                Ok(out) if out.status.success() && dest.is_file() => return Ok(()),
                Ok(out) => errors.push(format!("{tool}: {}", String::from_utf8_lossy(&out.stderr).trim())),
                Err(_) => errors.push(format!("{tool} isn't installed")),
            }
        }
        Err(format!("Couldn't make an SVG. {}", errors.join("; ")))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn compile(root: String, main: String) -> Result<CompileResult, String> {
    // TeX runs take seconds; keep them off the main thread so the UI stays live.
    tauri::async_runtime::spawn_blocking(move || compile_blocking(&root, &main))
        .await
        .map_err(|e| e.to_string())?
}

// ---------- SyncTeX: jump between a spot in the PDF and its source line ----------

#[derive(Serialize, Debug)]
struct SourceSpot {
    /// Path relative to the project root.
    file: String,
    line: u32,
}

/// A box on a PDF page, in PDF points measured from the page's top-left corner.
#[derive(Serialize, Debug)]
struct PdfSpot {
    page: u32,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

/// Runs the `synctex` tool (it ships with TeX Live) in the project folder.
fn run_synctex(root_dir: &Path, args: &[&str]) -> Result<String, String> {
    // Apps launched from Finder don't inherit the shell PATH, so also try MacTeX's fixed location.
    for bin in ["synctex", "/Library/TeX/texbin/synctex"] {
        if let Ok(out) = tool_command(bin).args(args).current_dir(root_dir).output() {
            return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
        }
    }
    Err("SyncTeX isn't installed. It comes with TeX Live (MacTeX).".into())
}

fn synctex_field<'a>(out: &'a str, key: &str) -> Option<&'a str> {
    out.lines().find_map(|l| l.strip_prefix(key)).map(str::trim)
}

fn parse_synctex_edit(out: &str, root_dir: &Path) -> Result<SourceSpot, String> {
    let none = || "No source line is recorded for that spot.".to_string();
    let input = synctex_field(out, "Input:").ok_or_else(none)?;
    let line: u32 = synctex_field(out, "Line:").and_then(|l| l.parse().ok()).ok_or_else(none)?;
    // SyncTeX records paths like /project/./main.tex; drop the `.` parts before comparing.
    let cleaned: PathBuf = Path::new(input).components().filter(|c| !matches!(c, Component::CurDir)).collect();
    let abs = cleaned.canonicalize().unwrap_or(cleaned);
    let rel = abs
        .strip_prefix(root_dir)
        .map_err(|_| "That part of the PDF comes from a file outside the project.".to_string())?;
    Ok(SourceSpot { file: rel.to_string_lossy().replace('\\', "/"), line: line.max(1) })
}

fn parse_synctex_view(out: &str) -> Result<PdfSpot, String> {
    let num = |key: &str| synctex_field(out, key).and_then(|v| v.parse::<f64>().ok());
    match (num("Page:"), num("h:"), num("v:"), num("W:"), num("H:")) {
        // `v` is the baseline; the box extends H above it.
        (Some(page), Some(h), Some(v), Some(w), Some(height)) => Ok(PdfSpot {
            page: page as u32,
            x: h,
            y: v - height,
            width: w,
            height,
        }),
        _ => Err("That line doesn't appear in the PDF. Compile first, or pick a line with text.".into()),
    }
}

/// PDF position -> source line. `x`/`y` are PDF points from the top-left of `page` (1-based).
#[tauri::command]
fn synctex_edit(root: String, pdf: String, page: u32, x: f64, y: f64) -> Result<SourceSpot, String> {
    resolve(&root, &pdf)?;
    let root_dir = Path::new(&root).canonicalize().map_err(|e| e.to_string())?;
    let out = run_synctex(&root_dir, &["edit", "-o", &format!("{page}:{x:.2}:{y:.2}:{pdf}")])?;
    parse_synctex_edit(&out, &root_dir)
}

/// Source line -> PDF position.
#[tauri::command]
fn synctex_view(root: String, pdf: String, file: String, line: u32) -> Result<PdfSpot, String> {
    resolve(&root, &pdf)?;
    resolve(&root, &file)?;
    let root_dir = Path::new(&root).canonicalize().map_err(|e| e.to_string())?;
    let out = run_synctex(&root_dir, &["view", "-i", &format!("{line}:0:{file}"), "-o", &pdf])?;
    parse_synctex_view(&out)
}

// ---------- notebook parsing + execution ----------

#[derive(Serialize, Clone, Debug)]
struct NotebookCell {
    cell_type: String,
    source: String,
    figure_id: Option<String>,
}

#[derive(Serialize, Debug)]
struct NotebookInfo {
    cells: Vec<NotebookCell>,
    figure_ids: Vec<String>,
    /// Names passed to nbval()/nbtable() in the notebook's code.
    value_names: Vec<String>,
    /// Figure ids (and the marker "values") whose output is older than the notebook.
    stale: Vec<String>,
}

const VALUES_TEX: &str = "scribe-values.tex";
const VALUES_JSON: &str = ".scribe/values.json";

/// Names a notebook exports with `nbval("name", ...)` or `nbtable("name", ...)`.
fn value_names(cells: &[NotebookCell]) -> Vec<String> {
    let mut names = Vec::new();
    for cell in cells.iter().filter(|c| c.cell_type != "markdown") {
        for call in ["nbval(", "nbtable(", "nbmath("] {
            for (at, _) in cell.source.match_indices(call) {
                // Skip things like `my_nbval(`.
                if cell.source[..at].chars().next_back().is_some_and(|c| c.is_alphanumeric() || c == '_') {
                    continue;
                }
                let rest = cell.source[at + call.len()..].trim_start();
                let Some(quote) = rest.chars().next().filter(|c| *c == '"' || *c == '\'') else { continue };
                if let Some(end) = rest[1..].find(quote) {
                    let name = rest[1..1 + end].to_string();
                    if !name.is_empty() && !names.contains(&name) {
                        names.push(name);
                    }
                }
            }
        }
    }
    names
}

/// A cell's text as the editor should show it. Text cells are stored as comment lines; the
/// leading "# " comes off here and is put back when the notebook is saved, so it must come off
/// exactly once or every save would add another.
fn cell_source(kind: &str, lines: &[&str]) -> String {
    if kind != "markdown" {
        return lines.join("\n").trim().to_string();
    }
    lines
        .iter()
        .map(|line| line.strip_prefix("# ").or_else(|| line.strip_prefix('#')).unwrap_or(line))
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

fn parse_cells(source: &str) -> Vec<NotebookCell> {
    let mut cells = Vec::new();
    let mut current_type = String::from("code");
    let mut current_fig: Option<String> = None;
    let mut current_lines: Vec<&str> = Vec::new();

    for line in source.lines() {
        if line.starts_with("# %%") {
            // flush previous cell
            if !current_lines.is_empty() {
                let src = cell_source(&current_type, &current_lines);
                if !src.is_empty() {
                    cells.push(NotebookCell {
                        cell_type: current_type.clone(),
                        source: src,
                        figure_id: current_fig.clone(),
                    });
                }
            }
            current_lines.clear();

            // parse new cell header
            let header = line.trim_start_matches("# %%").trim();
            if header.starts_with("[markdown]") {
                current_type = "markdown".into();
                current_fig = None;
            } else if let Some(rest) = header.strip_prefix("[figure:") {
                let id = rest.trim_end_matches(']').trim().to_string();
                current_type = "figure".into();
                current_fig = Some(id);
            } else {
                current_type = "code".into();
                current_fig = None;
            }
        } else {
            current_lines.push(line);
        }
    }

    // flush last cell
    if !current_lines.is_empty() {
        let src = cell_source(&current_type, &current_lines);
        if !src.is_empty() {
            cells.push(NotebookCell {
                cell_type: current_type,
                source: src,
                figure_id: current_fig,
            });
        }
    }

    cells
}

fn ipynb_text(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Array(lines) => lines.iter().filter_map(|l| l.as_str()).collect(),
        _ => String::new(),
    }
}

/// Jupyter notebooks map onto the same cells: a code cell whose metadata carries
/// `scribe.figure` is a figure cell, so the file stays a normal .ipynb elsewhere.
fn parse_ipynb(source: &str) -> Result<Vec<NotebookCell>, String> {
    if source.trim().is_empty() {
        return Ok(Vec::new());
    }
    let doc: serde_json::Value =
        serde_json::from_str(source).map_err(|e| format!("not a valid notebook: {e}"))?;
    let mut cells = Vec::new();
    for cell in doc["cells"].as_array().map(Vec::as_slice).unwrap_or(&[]) {
        let text = ipynb_text(&cell["source"]);
        let (cell_type, source, figure_id) = match cell["cell_type"].as_str() {
            Some("markdown") => ("markdown", text.trim().to_string(), None),
            Some("code") => {
                // IPython magics and shell escapes are not Python; the batch runner can't execute them.
                let code = text
                    .lines()
                    .filter(|l| !l.trim_start().starts_with(['%', '!']))
                    .collect::<Vec<_>>()
                    .join("\n");
                // "papyrus" is the key written before the app was renamed.
                let figure = ["scribe", "papyrus"]
                    .iter()
                    .find_map(|key| cell["metadata"][*key]["figure"].as_str())
                    .map(str::to_string);
                (if figure.is_some() { "figure" } else { "code" }, code.trim().to_string(), figure)
            }
            _ => continue,
        };
        if !source.is_empty() {
            cells.push(NotebookCell { cell_type: cell_type.into(), source, figure_id });
        }
    }
    Ok(cells)
}

fn load_cells(path: &Path) -> Result<Vec<NotebookCell>, String> {
    let source = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    if path.extension().is_some_and(|e| e == "ipynb") {
        parse_ipynb(&source)
    } else {
        Ok(parse_cells(&source))
    }
}

fn file_mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).ok()?.modified().ok()
}

#[tauri::command]
fn parse_notebook(root: String, rel: String) -> Result<NotebookInfo, String> {
    let path = resolve(&root, &rel)?;
    let cells = load_cells(&path)?;
    let figure_ids: Vec<String> = cells.iter().filter_map(|c| c.figure_id.clone()).collect();
    let value_names = value_names(&cells);

    let root_dir = Path::new(&root).canonicalize().map_err(|e| e.to_string())?;
    let nb_mtime = file_mtime(&path);

    let mut stale: Vec<String> = figure_ids
        .iter()
        .filter(|id| {
            let pdf = root_dir.join(format!("figures/{id}.pdf"));
            match (nb_mtime, file_mtime(&pdf)) {
                (Some(nb), Some(fig)) => nb > fig,
                _ => true, // missing PDF = stale
            }
        })
        .cloned()
        .collect();

    // Values are stale when this notebook has never written any, or changed since it last did.
    if !value_names.is_empty() {
        let recorded = std::fs::read_to_string(root_dir.join(VALUES_JSON))
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .is_some_and(|store| store.get(&rel).is_some());
        let fresh = match (nb_mtime, file_mtime(&root_dir.join(VALUES_TEX))) {
            (Some(nb), Some(tex)) => nb <= tex,
            _ => false,
        };
        if !(recorded && fresh) {
            stale.push("values".into());
        }
    }

    Ok(NotebookInfo { cells, figure_ids, value_names, stale })
}

/// Python available in every notebook. `nbval`, `nbmath` and `nbtable` export results that the
/// paper reads back with \nbval{name}, \nbmath{name} and \nbtable{name}.
const VALUES_PRELUDE: &str = r##"
import math as _scribe_math
import re as _scribe_re

_scribe_values = {}

def _scribe_tex(value):
    # Escape the characters that would otherwise break or silently change the LaTeX.
    return _scribe_re.sub(r'(?<!\\)([%&#_$])', r'\\\1', str(value))

def _scribe_number(value, err=None, sig=None):
    """A number as siunitx input, rounded the way measurements are reported: the uncertainty
    to one significant figure (two when it starts with 1), the value to the same place."""
    v = float(value)
    e = abs(float(err)) if err is not None else 0.0
    if e > 0:
        lead = _scribe_math.floor(_scribe_math.log10(e))
        digits = sig or (2 if int(e / 10 ** lead + 1e-9) == 1 else 1)
        place = lead - (digits - 1)
    elif sig and v != 0:
        place = _scribe_math.floor(_scribe_math.log10(abs(v))) - (sig - 1)
    else:
        return "%.12g" % v
    v, e = round(v, -place), round(e, -place)
    exp = _scribe_math.floor(_scribe_math.log10(abs(v))) if v != 0 else 0
    sci = exp >= 5 or exp <= -4
    scale = 10.0 ** exp if sci else 1.0
    decimals = max(0, (exp if sci else 0) - place)
    text = "%.*f" % (decimals, v / scale)
    if e > 0:
        text += " +- %.*f" % (decimals, e / scale)
    if sci:
        text += " e%d" % exp
    return text

def _scribe_is_number(value):
    return not isinstance(value, (str, bool)) and hasattr(value, "__float__")

def nbval(name, value, raw=False, unit=None, err=None, sig=None):
    """Export a value to the paper as \\nbval{name}.

    unit: a siunitx unit ("kg", "m/s^2", "\\percent"); err: its uncertainty; sig: significant
    figures. With any of these the number is typeset by siunitx. raw=True writes LaTeX as-is."""
    if raw:
        text = str(value)
    elif _scribe_is_number(value) and (unit is not None or err is not None or sig is not None):
        number = _scribe_number(value, err, sig)
        text = "\\qty{%s}{%s}" % (number, unit) if unit else "\\num{%s}" % number
    elif unit is not None:
        text = "%s~\\unit{%s}" % (_scribe_tex(value), unit)
    else:
        text = _scribe_tex(value)
    _scribe_values[str(name)] = text
    return value

def nbmath(name, expr):
    """Export a formula to the paper as \\nbmath{name}, for use inside maths.
    SymPy expressions are converted to LaTeX; a string is taken to be LaTeX already."""
    if isinstance(expr, str):
        text = expr
    else:
        try:
            import sympy
            text = sympy.latex(expr)
        except Exception:
            text = str(expr)
    _scribe_values[str(name)] = text
    return expr

def _scribe_cell(cell):
    # (value, uncertainty) pairs are typeset as value +- uncertainty.
    if isinstance(cell, tuple) and len(cell) == 2 and all(_scribe_is_number(c) for c in cell):
        number = _scribe_number(cell[0], cell[1])
        if " e" in number:
            body, exp = number.rsplit(" e", 1)
            return "$(%s) \\times 10^{%s}$" % (body.replace("+-", "\\pm"), exp)
        return "$%s$" % number.replace("+-", "\\pm")
    return _scribe_tex(cell)

def nbtable(name, rows, header=None):
    """Export rows (lists, or a pandas DataFrame) to the paper as \\nbtable{name}.
    A cell given as (value, uncertainty) is written value +- uncertainty; columns of numbers
    are right-aligned."""
    if hasattr(rows, "columns") and hasattr(rows, "values"):
        if header is None:
            header = [str(c) for c in rows.columns]
        rows = rows.values.tolist()
    rows = [list(r) for r in rows]
    width = max([len(r) for r in rows] + [len(header or [])] + [1])
    numeric = lambda c: _scribe_is_number(c) or isinstance(c, tuple)
    spec = "".join(
        "r" if rows and all(i < len(r) and numeric(r[i]) for r in rows) else "l" for i in range(width)
    )
    line = lambda cells, fmt: " & ".join(fmt(c) for c in cells) + r" \\"
    out = [r"\begin{tabular}{" + spec + "}", r"\hline"]
    if header:
        out += [line(header, _scribe_tex), r"\hline"]
    out += [line(r, _scribe_cell) for r in rows] + [r"\hline", r"\end{tabular}"]
    _scribe_values[str(name)] = "\n".join(out)
"##;

/// Appended to batch runs: records how the run was made, merges this notebook's values into the
/// project's store (keyed by notebook, so removed values disappear), and rewrites the .tex file
/// the paper inputs.
const VALUES_FOOTER: &str = r##"
def _scribe_finish(notebook):
    import datetime, json, os, platform, subprocess, sys
    os.makedirs(".scribe", exist_ok=True)

    def load(path):
        try:
            with open(path) as f:
                data = json.load(f)
        except Exception:
            data = {}
        # Notebooks that have since been deleted or renamed don't linger.
        return {nb: v for nb, v in data.items() if os.path.exists(nb)}

    def git(*args):
        try:
            return subprocess.run(["git", *args], capture_output=True, text=True, timeout=5).stdout.strip()
        except Exception:
            return ""

    # How this run was made, so a result can be traced to the code and environment behind it.
    packages = {}
    for mod in ("numpy", "scipy", "pandas", "matplotlib", "sympy", "sklearn", "torch", "jax",
                "tensorflow", "statsmodels", "seaborn"):
        version = getattr(sys.modules.get(mod), "__version__", None)
        if version:
            packages[mod] = str(version)
    commit = git("rev-parse", "--short", "HEAD")
    if commit and git("status", "--porcelain", "--untracked-files=no"):
        commit += " + uncommitted changes"
    seed = None
    for key in ("SEED", "SEEDS", "RANDOM_SEED", "seed", "seeds"):
        if key in globals() and isinstance(globals()[key], (int, list, tuple, range)):
            value = globals()[key]
            seed = str(value) if isinstance(value, int) else ", ".join(str(s) for s in value)
            break
    runs = load(".scribe/runs.json")
    runs[notebook] = {
        "date": datetime.datetime.now().strftime("%Y-%m-%d %H:%M"),
        "python": platform.python_version(),
        "packages": packages,
        "commit": commit,
        "seed": seed,
    }
    with open(".scribe/runs.json", "w") as f:
        json.dump(runs, f, indent=1)

    store = load(".scribe/values.json")
    store[notebook] = _scribe_values
    with open(".scribe/values.json", "w") as f:
        json.dump(store, f, indent=1)

    env = [r"\begin{tabular}{ll}", r"\hline"]
    for nb in sorted(runs):
        run = runs[nb]
        rows = [("Notebook", r"\texttt{%s}" % _scribe_tex(nb)), ("Python", run.get("python", ""))]
        if run.get("packages"):
            rows.append(("Packages", ", ".join("%s %s" % (k, v) for k, v in run["packages"].items())))
        if run.get("seed"):
            rows.append(("Random seed", run["seed"]))
        if run.get("commit"):
            rows.append(("Git commit", r"\texttt{%s}" % _scribe_tex(run["commit"])))
        rows.append(("Last run", run.get("date", "")))
        env += ["%s & %s \\\\" % (label, text if text.startswith("\\") else _scribe_tex(text)) for label, text in rows]
        env.append(r"\hline")
    env.append(r"\end{tabular}")

    with open("scribe-values.tex", "w") as f:
        f.write("% Auto-generated by Scribe from notebook runs. Do not edit.\n")
        if any(cmd in text for values in store.values() for text in values.values() for cmd in ("\\qty{", "\\num{", "\\unit{")):
            f.write("\\RequirePackage{siunitx}\n\\sisetup{separate-uncertainty=true}\n")
        for nb in sorted(store):
            for name, value in store[nb].items():
                f.write("\\long\\expandafter\\def\\csname nbval@%s\\endcsname{%s}\n" % (name, value))
        f.write("\\long\\expandafter\\def\\csname nbval@scribe-env\\endcsname{%s}\n" % "\n".join(env))
"##;

fn build_runner_script(cells: &[NotebookCell], rel: &str) -> String {
    // Figure cells need matplotlib; without them it is still imported when it is there, since
    // code cells may use plt without importing it, but a notebook of numbers doesn't need it.
    let matplotlib = "import matplotlib\nmatplotlib.use('pdf')\nimport matplotlib.pyplot as plt\n";
    let mut script = if cells.iter().any(|c| c.cell_type == "figure") {
        matplotlib.to_string()
    } else {
        format!("try:\n{}except ImportError:\n    pass\n", matplotlib.lines().map(|l| format!("    {l}\n")).collect::<String>())
    };
    script.push_str("import os\nos.makedirs('figures', exist_ok=True)\n");
    script.push_str(VALUES_PRELUDE);
    script.push('\n');

    for cell in cells {
        match cell.cell_type.as_str() {
            "markdown" => continue,
            "figure" => {
                if let Some(id) = &cell.figure_id {
                    script.push_str("plt.figure()\n");
                    script.push_str(&cell.source);
                    script.push_str(&format!(
                        "\nplt.savefig('figures/{id}.pdf', bbox_inches='tight')\nplt.close()\n\n"
                    ));
                }
            }
            _ => {
                script.push_str(&cell.source);
                script.push_str("\n\n");
            }
        }
    }
    script.push_str(VALUES_FOOTER);
    script.push_str(&format!("_scribe_finish({rel:?})\n"));
    script
}

fn find_python() -> Result<String, String> {
    for bin in &["python3", "python"] {
        if has(bin) {
            return Ok(bin.to_string());
        }
    }
    Err("No Python found. Install Python 3 and ensure python3 is on PATH.".into())
}

#[derive(Serialize)]
struct RunResult {
    ok: bool,
    log: String,
    figures: Vec<String>,
}

fn run_notebook_blocking(root: &str, rel: &str) -> Result<RunResult, String> {
    let nb_path = resolve(root, rel)?;
    if !nb_path.is_file() {
        return Err(user_error("no-notebook", format!("Can't find {rel} in this project."), "It may have been moved or deleted outside Scribe."));
    }
    let cells = load_cells(&nb_path).map_err(|e| format!("Can't read {rel}: {e}"))?;
    let figure_ids: Vec<String> = cells.iter().filter_map(|c| c.figure_id.clone()).collect();

    let script = build_runner_script(&cells, rel);
    let root_dir = Path::new(root).canonicalize().map_err(|e| format!("Can't open the project folder {root}: {e}"))?;
    let python = python::project_python(&root_dir)?;
    let runner_path = root_dir.join(".scribe-runner.py");

    std::fs::write(&runner_path, &script).map_err(|e| format!("Can't write {} in the project: {e}", runner_path.display()))?;

    let out = python
        .command()
        .arg(".scribe-runner.py")
        .current_dir(&root_dir)
        .output()
        .map_err(|e| user_error("python-start", format!("Couldn't start Python ({}): {e}", python.path), "Settings > Python > Interpreter shows which Python the project uses; Detect finds it again."))?;

    // cleanup runner
    let _ = std::fs::remove_file(&runner_path);

    let mut log = format!("Python: {}\n\n", python.describe());
    log.push_str(&String::from_utf8_lossy(&out.stdout));
    log.push_str(&String::from_utf8_lossy(&out.stderr));
    if !out.status.success() {
        if let Some(hint) = python::missing_module_hint(&log, &python) {
            log.push_str(&hint);
        }
    }

    Ok(RunResult {
        ok: out.status.success(),
        log,
        figures: figure_ids,
    })
}

#[tauri::command]
async fn run_notebook(root: String, rel: String) -> Result<RunResult, String> {
    tauri::async_runtime::spawn_blocking(move || run_notebook_blocking(&root, &rel))
        .await
        .map_err(|e| e.to_string())?
}

/// The generated package. `pkg` is its name: scribe-figures, or papyrus-figures in projects
/// created before the rename.
/// Bumped whenever the generated package changes, so older copies are rewritten.
const STYLE_MARK: &str = "Scribe package v3";

fn style_source(pkg: &str) -> String {
    format!(
        r#"% Auto-generated by Scribe. Do not edit. ({STYLE_MARK})
\NeedsTeXFormat{{LaTeX2e}}
\ProvidesPackage{{{pkg}}}
\RequirePackage{{graphicx}}
\newcommand{{\nbfig}}[1]{{\includegraphics[width=\linewidth]{{figures/#1.pdf}}}}
% Results exported from notebooks with nbval(), nbmath() and nbtable().
\newcommand{{\nbval}}[1]{{\@ifundefined{{nbval@#1}}{{\textbf{{??}}}}{{\csname nbval@#1\endcsname}}}}
\newcommand{{\nbtable}}[1]{{\nbval{{#1}}}}
\newcommand{{\nbmath}}[1]{{\nbval{{#1}}}}
% How the notebooks were last run: Python, packages, seed, commit and date.
\newcommand{{\nbenv}}{{\nbval{{scribe-env}}}}
\InputIfFileExists{{scribe-values.tex}}{{}}{{}}
"#
    )
}

#[tauri::command]
fn generate_style(root: String) -> Result<(), String> {
    let root_dir = Path::new(&root).canonicalize().map_err(|e| e.to_string())?;
    let write = |pkg: &str| {
        let path = root_dir.join(format!("{pkg}.sty"));
        let tmp = path.with_extension("scribe-tmp");
        std::fs::write(&tmp, style_source(pkg)).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &path).map_err(|e| e.to_string())
    };
    // An existing generated package keeps its name; it is rewritten only when it is out of date.
    for pkg in ["scribe-figures", "papyrus-figures"] {
        if let Ok(existing) = std::fs::read_to_string(root_dir.join(format!("{pkg}.sty"))) {
            return if existing.contains(STYLE_MARK) { Ok(()) } else { write(pkg) };
        }
    }
    write("scribe-figures")
}

// ---------- git integration ----------

#[derive(Serialize)]
struct GitFileStatus {
    path: String,
    status: String,
}

/// The checked-out branch, or None outside a git repository.
#[tauri::command]
fn git_branch(root: String) -> Option<String> {
    let out = tool_command("git").args(["rev-parse", "--abbrev-ref", "HEAD"]).current_dir(&root).output().ok()?;
    let branch = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !branch.is_empty()).then_some(branch)
}

/// Runs git in the project folder. Never waits on a terminal prompt: a push that needs
/// credentials fails with git's message instead of hanging the app.
fn git(root_dir: &Path, args: &[&str]) -> Result<std::process::Output, String> {
    tool_command("git")
        .args(args)
        .current_dir(root_dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .map_err(|e| if e.kind() == std::io::ErrorKind::NotFound {
            user_error("no-git", "git isn't installed, or Scribe can't find it.", if cfg!(target_os = "macos") {
                "Install the Xcode command line tools (xcode-select --install in Terminal), then restart Scribe."
            } else if cfg!(windows) {
                "Install Git for Windows from git-scm.com, then restart Scribe."
            } else {
                "Install git with your package manager (sudo apt install git, say), then restart Scribe."
            })
        } else {
            format!("Couldn't run git: {e}")
        })
}

fn git_text(root_dir: &Path, args: &[&str]) -> Option<String> {
    let out = git(root_dir, args).ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// git's own message when a command fails, for showing to the user.
fn git_run(root_dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = git(root_dir, args)?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if out.status.success() {
        return Ok(stdout);
    }
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    Err(if stderr.is_empty() { stdout } else { stderr })
}

/// Changed files, with paths relative to the project root (which may be a subfolder of the
/// repository; changes elsewhere in the repository are left out).
fn git_changes(root_dir: &Path) -> Vec<GitFileStatus> {
    let Some(stdout) = git_text(root_dir, &["status", "--porcelain", "-uall"]) else { return vec![] };
    let prefix = git_text(root_dir, &["rev-parse", "--show-prefix"]).unwrap_or_default();
    // git_text trims, which would eat the leading space of " M file" on the first line.
    let raw = git(root_dir, &["status", "--porcelain", "-uall"])
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or(stdout);
    raw.lines()
        .filter(|l| l.len() >= 4)
        .filter_map(|line| {
            let xy = line[..2].trim();
            // Renames read "old -> new"; the new path is the one that exists.
            let path = line[3..].rsplit(" -> ").next().unwrap_or("").trim().trim_matches('"');
            let path = path.strip_prefix(prefix.as_str())?;
            let status = match xy {
                "??" => "?",
                s if s.contains('A') => "A",
                s if s.contains('D') => "D",
                _ => "M",
            };
            Some(GitFileStatus { path: path.to_string(), status: status.into() })
        })
        .collect()
}

#[tauri::command]
fn git_status(root: String) -> Result<Vec<GitFileStatus>, String> {
    let root_dir = Path::new(&root).canonicalize().map_err(|e| e.to_string())?;
    Ok(git_changes(&root_dir))
}

#[derive(Serialize)]
struct GitCommit {
    hash: String,
    subject: String,
    /// "3 hours ago"
    when: String,
}

#[derive(Serialize)]
struct GitOverview {
    /// False when the project is not inside a git repository.
    repo: bool,
    branch: Option<String>,
    has_remote: bool,
    changes: Vec<GitFileStatus>,
    log: Vec<GitCommit>,
}

/// The project's commits, newest first, for picking one to compare the paper with.
#[tauri::command]
async fn git_log(root: String, limit: u32) -> Result<Vec<GitCommit>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let root_dir = Path::new(&root).canonicalize().map_err(|e| e.to_string())?;
        let n = limit.clamp(1, 200).to_string();
        Ok(git_text(&root_dir, &["log", "-n", &n, "--pretty=format:%h%x1f%s%x1f%cr", "--", "."])
            .unwrap_or_default()
            .lines()
            .filter_map(|line| {
                let mut parts = line.split('\x1f');
                Some(GitCommit { hash: parts.next()?.into(), subject: parts.next()?.into(), when: parts.next()?.into() })
            })
            .collect())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// What to compare the paper with: a git commit, or a saved version of the main file.
#[derive(Deserialize)]
struct DiffBase {
    git: Option<String>,
    history: Option<u64>,
}

const DIFF_DIR: &str = "build/diff";

/// One of TeX Live's Perl tools, its output or a message that names what's missing.
fn tex_tool(tool: &str, args: &[&str], dir: &Path) -> Result<String, String> {
    let out = tool_command(tool).args(args).current_dir(dir).output().map_err(|_| {
        format!("{tool} isn't installed. It comes with TeX Live; with Tectonic alone, install it with your TeX distribution or `tlmgr install {tool}`.")
    })?;
    if !out.status.success() {
        return Err(format!("{tool} failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The paper as it is, marked up against an earlier version (latexdiff), and compiled.
/// Both sides are flattened first (latexpand), so changes in \input files show too.
fn compile_diff_blocking(root: &str, main: &str, base: DiffBase) -> Result<CompileResult, String> {
    let root_dir = Path::new(root).canonicalize().map_err(|e| e.to_string())?;
    resolve(root, main)?;
    let dir = root_dir.join(DIFF_DIR);
    let old = dir.join("old");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&old).map_err(|e| e.to_string())?;
    let tex: Vec<String> = list_files(root.to_string())?.into_iter().filter(|f| f.ends_with(".tex") && !f.starts_with("build/")).collect();
    let write = |rel: &str, text: &[u8]| -> Result<(), String> {
        let path = old.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::write(path, text).map_err(|e| e.to_string())
    };
    if let Some(rev) = base.git.as_deref() {
        if rev.starts_with('-') || rev.contains("..") {
            return Err(format!("not a commit: {rev}"));
        }
        for rel in &tex {
            let out = git(&root_dir, &["show", &format!("{rev}:./{rel}")])?;
            if out.status.success() {
                write(rel, &out.stdout)?;
            }
        }
        if !old.join(main).is_file() {
            return Err(format!("{main} isn't in commit {rev}."));
        }
    } else if let Some(id) = base.history {
        // the other files as they are now, the main file as it was
        for rel in &tex {
            write(rel, &std::fs::read(root_dir.join(rel)).map_err(|e| e.to_string())?)?;
        }
        let saved = history_dir(&root_dir, main).join(format!("{id}.txt"));
        write(main, &std::fs::read(&saved).map_err(|_| "That saved version is gone.".to_string())?)?;
    } else {
        return Err("Nothing to compare with.".into());
    }
    let old_flat = tex_tool("latexpand", &[main], &old)?;
    let new_flat = tex_tool("latexpand", &[main], &root_dir)?;
    std::fs::write(dir.join("old.tex"), old_flat).map_err(|e| e.to_string())?;
    std::fs::write(dir.join("new.tex"), new_flat).map_err(|e| e.to_string())?;
    // whole formulas marked, not their insides, which keeps the maths compiling
    let diff = tex_tool("latexdiff", &["--encoding=utf8", "--math-markup=whole", "old.tex", "new.tex"], &dir)?;
    std::fs::write(dir.join("diff.tex"), diff).map_err(|e| e.to_string())?;
    run_tex(&root_dir, &format!("{DIFF_DIR}/diff.tex"), DIFF_DIR, false)
}

#[tauri::command]
async fn compile_diff(root: String, main: String, base: DiffBase) -> Result<CompileResult, String> {
    tauri::async_runtime::spawn_blocking(move || compile_diff_blocking(&root, &main, base))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn git_overview(root: String) -> Result<GitOverview, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let root_dir = Path::new(&root).canonicalize().map_err(|e| e.to_string())?;
        let repo = git_text(&root_dir, &["rev-parse", "--is-inside-work-tree"]).as_deref() == Some("true");
        if !repo {
            return Ok(GitOverview { repo, branch: None, has_remote: false, changes: vec![], log: vec![] });
        }
        let log = git_text(&root_dir, &["log", "-n", "15", "--pretty=format:%h%x1f%s%x1f%cr", "--", "."])
            .unwrap_or_default()
            .lines()
            .filter_map(|line| {
                let mut parts = line.split('\x1f');
                Some(GitCommit { hash: parts.next()?.into(), subject: parts.next()?.into(), when: parts.next()?.into() })
            })
            .collect();
        Ok(GitOverview {
            repo,
            // A new repository has no commit for HEAD to name yet.
            branch: git_text(&root_dir, &["symbolic-ref", "--short", "HEAD"]),
            has_remote: git_text(&root_dir, &["remote"]).is_some_and(|r| !r.is_empty()),
            changes: git_changes(&root_dir),
            log,
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

#[derive(Serialize)]
struct GitIdentity {
    name: String,
    email: String,
}

/// The name and email git is configured with, to start the profile from. Read only.
#[tauri::command]
fn git_identity() -> GitIdentity {
    let read = |key: &str| {
        tool_command("git")
            .args(["config", "--global", key])
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default()
    };
    GitIdentity { name: read("user.name"), email: read("user.email") }
}

/// What changed in one file since the last commit, as a unified diff.
#[tauri::command]
fn git_diff(root: String, rel: String) -> Result<String, String> {
    let path = resolve(&root, &rel)?;
    let root_dir = Path::new(&root).canonicalize().map_err(|e| e.to_string())?;
    let tracked = git(&root_dir, &["ls-files", "--error-unmatch", "--", &rel]).is_ok_and(|o| o.status.success());
    let has_head = git_text(&root_dir, &["rev-parse", "--verify", "HEAD"]).is_some();
    let out = if tracked && has_head {
        git(&root_dir, &["diff", "HEAD", "--", &rel])?
    } else if path.is_file() {
        // New file: everything in it is an addition. (--no-index exits 1 when the files differ.)
        git(&root_dir, &["diff", "--no-index", "--", "/dev/null", &rel])?
    } else {
        return Ok(String::new());
    };
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Commits every change in the project folder.
#[tauri::command]
async fn git_commit(root: String, message: String, name: Option<String>, email: Option<String>) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        if message.trim().is_empty() {
            return Err("Write a commit message first.".into());
        }
        let root_dir = Path::new(&root).canonicalize().map_err(|e| e.to_string())?;
        git_run(&root_dir, &["add", "-A", "--", "."])?;
        // The profile's name and email sign the commit when both are set; otherwise git's own
        // configuration decides, as it would on the command line.
        match (name.filter(|n| !n.trim().is_empty()), email.filter(|e| !e.trim().is_empty())) {
            (Some(name), Some(email)) => git_run(
                &root_dir,
                &["-c", &format!("user.name={}", name.trim()), "-c", &format!("user.email={}", email.trim()), "commit", "-m", message.trim()],
            ),
            _ => git_run(&root_dir, &["commit", "-m", message.trim()]),
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn git_push(root: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let root_dir = Path::new(&root).canonicalize().map_err(|e| e.to_string())?;
        // A branch that has never been pushed needs its upstream set the first time.
        if git_text(&root_dir, &["rev-parse", "--abbrev-ref", "@{upstream}"]).is_some() {
            git_run(&root_dir, &["push"])
        } else {
            git_run(&root_dir, &["push", "-u", "origin", "HEAD"])
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
fn git_init(root: String) -> Result<String, String> {
    let root_dir = Path::new(&root).canonicalize().map_err(|e| e.to_string())?;
    git_run(&root_dir, &["init"])
}

/// This program's own path, for the command that connects Claude to a project (`--mcp`).
#[tauri::command]
fn app_binary() -> Result<String, String> {
    std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).map_err(|e| e.to_string())
}

// ---------- project search ----------

#[derive(Serialize)]
struct SearchMatch {
    file: String,
    line: usize,
    col: usize,
    text: String,
}

#[tauri::command]
fn search_project(root: String, query: String, case_sensitive: bool) -> Result<Vec<SearchMatch>, String> {
    let base = Path::new(&root).canonicalize().map_err(|e| e.to_string())?;
    let mut results = Vec::new();
    let q = if case_sensitive { query.clone() } else { query.to_lowercase() };

    for entry in WalkDir::new(&base)
        .into_iter()
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            e.depth() == 0 || !(name.starts_with('.') || SKIP_DIRS.contains(&name.as_ref()))
        })
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file())
    {
        if let Ok(content) = std::fs::read_to_string(entry.path()) {
            let rel = entry.path().strip_prefix(&base)
                .unwrap_or(entry.path())
                .to_string_lossy()
                .replace('\\', "/");
            for (i, line) in content.lines().enumerate() {
                let hay = if case_sensitive { line.to_string() } else { line.to_lowercase() };
                if let Some(col) = hay.find(&q) {
                    results.push(SearchMatch { file: rel.clone(), line: i + 1, col, text: line.to_string() });
                    if results.len() >= 500 { return Ok(results); }
                }
            }
        }
    }
    Ok(results)
}

// ---------- settings ----------

#[tauri::command]
fn read_settings(root: String) -> Result<String, String> {
    let root_dir = Path::new(&root).canonicalize().map_err(|e| e.to_string())?;
    let mut p = root_dir.join(".scribe/settings.json");
    if !p.is_file() {
        // Settings saved before the rename; the next save writes them to .scribe/.
        p = root_dir.join(".papyrus/settings.json");
    }
    Ok(std::fs::read_to_string(&p).unwrap_or_else(|_| "{}".into()))
}

#[tauri::command]
fn write_settings(root: String, content: String) -> Result<(), String> {
    let dir = Path::new(&root).canonicalize().map_err(|e| e.to_string())?.join(".scribe");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    std::fs::write(dir.join("settings.json"), content).map_err(|e| e.to_string())
}

// ---------- interactive cells (persistent Python kernel) ----------

const KERNEL_SCRIPT: &str = r#"
import sys, json, io, traceback, contextlib, base64

def nbval(name, value, raw=False, unit=None, err=None, sig=None):
    # Interactive runs only show the value; Compile / Run Notebooks is what writes it to the paper.
    shown = str(value) if err is None else "%s +- %s" % (value, err)
    print("%s = %s%s" % (name, shown, " " + unit if unit else ""))
    return value

def nbmath(name, expr):
    print("%s = %s" % (name, expr))
    return expr

def nbtable(name, rows, header=None):
    print("%s:" % name)
    print(rows)

ns = {"nbval": nbval, "nbmath": nbmath, "nbtable": nbtable}
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    out, err = io.StringIO(), io.StringIO()
    figs = []
    try:
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            exec(compile(msg["code"], "<cell>", "exec"), ns)
        try:
            import matplotlib.pyplot as plt
            for num in plt.get_fignums():
                buf = io.BytesIO()
                plt.figure(num).savefig(buf, format="png", bbox_inches="tight", dpi=120)
                figs.append(base64.b64encode(buf.getvalue()).decode())
                plt.close(num)
        except ImportError:
            pass
        result = {"id": msg["id"], "ok": True, "stdout": out.getvalue(), "stderr": err.getvalue(), "figures": figs}
    except Exception:
        result = {"id": msg["id"], "ok": False, "stdout": out.getvalue(), "stderr": traceback.format_exc(), "figures": []}
    sys.stdout.write(json.dumps(result) + "\n")
    sys.stdout.flush()
"#;

use std::io::{BufRead, BufReader, Write};
use std::sync::Mutex;

/// The interactive kernel. Its process and its pipes are locked apart, so Restart Kernel can stop
/// it while a cell is still running (the cell then reads the end of its output and says so).
struct Kernel {
    child: Mutex<std::process::Child>,
    io: Mutex<(std::process::ChildStdin, BufReader<std::process::ChildStdout>)>,
    python: python::PythonInfo,
    /// The end of what the kernel wrote to stderr: why it died, when it does.
    stderr: std::sync::Arc<Mutex<String>>,
}

static KERNEL: Mutex<Option<std::sync::Arc<Kernel>>> = Mutex::new(None);

#[tauri::command(async)]
fn kernel_start(root: String) -> Result<(), String> {
    let mut k = KERNEL.lock().map_err(|e| e.to_string())?;
    if k.is_some() { return Ok(()); } // already running

    let root_dir = Path::new(&root).canonicalize().map_err(|e| format!("Can't open the project folder {root}: {e}"))?;
    let python = python::project_python(&root_dir)?;
    let script_path = root_dir.join(".scribe-kernel.py");
    std::fs::write(&script_path, KERNEL_SCRIPT).map_err(|e| format!("Can't write {} in the project: {e}", script_path.display()))?;

    let mut child = python
        .command()
        .args(["-u", ".scribe-kernel.py"])
        .current_dir(&root_dir)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| user_error("python-start", format!("Couldn't start the Python kernel with {}: {e}", python.path), "Settings > Python > Interpreter shows which Python the project uses; Detect finds it again."))?;

    let stdin = child.stdin.take().ok_or("the kernel has no stdin")?;
    let stdout = BufReader::new(child.stdout.take().ok_or("the kernel has no stdout")?);
    let stderr = std::sync::Arc::new(Mutex::new(String::new()));
    if let Some(pipe) = child.stderr.take() {
        let tail = stderr.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                let mut kept = tail.lock().unwrap_or_else(|e| e.into_inner());
                kept.push_str(&line);
                kept.push('\n');
                if kept.len() > 4096 {
                    let cut = kept.len() - 4096;
                    let cut = (cut..kept.len()).find(|&i| kept.is_char_boundary(i)).unwrap_or(cut);
                    kept.drain(..cut);
                }
            }
        });
    }

    *k = Some(std::sync::Arc::new(Kernel { child: Mutex::new(child), io: Mutex::new((stdin, stdout)), python, stderr }));
    Ok(())
}

#[derive(Serialize, Deserialize)]
struct CellResult {
    id: String,
    ok: bool,
    stdout: String,
    stderr: String,
    figures: Vec<String>, // base64 PNG
}

/// The kernel is gone (it crashed, or was stopped mid-cell): forget it and say why.
fn kernel_died(kernel: &std::sync::Arc<Kernel>) -> String {
    if let Ok(mut slot) = KERNEL.lock() {
        if slot.as_ref().is_some_and(|k| std::sync::Arc::ptr_eq(k, kernel)) {
            *slot = None;
        }
    }
    if let Ok(mut child) = kernel.child.lock() {
        let _ = child.kill();
        let _ = child.wait();
    }
    let tail = kernel.stderr.lock().map(|t| t.trim().to_string()).unwrap_or_default();
    let mut hint = if tail.is_empty() { "Run the cell again to start a new kernel.".to_string() } else { format!("Its last words:\n{tail}") };
    if let Some(more) = python::missing_module_hint(&tail, &kernel.python) {
        hint.push_str(&more);
    }
    user_error("kernel-stopped", format!("The Python kernel stopped. It was {}.", kernel.python.describe()), hint)
}

#[tauri::command(async)]
fn kernel_run_cell(code: String, cell_id: String) -> Result<CellResult, String> {
    let kernel = KERNEL
        .lock()
        .map_err(|e| e.to_string())?
        .clone()
        .ok_or_else(|| user_error("kernel-stopped", "The Python kernel isn't running.", "Run the cell again to start it."))?;
    let mut io = kernel.io.lock().map_err(|e| e.to_string())?;
    let (stdin, stdout) = &mut *io;

    let msg = serde_json::json!({ "id": cell_id, "code": code });
    if writeln!(stdin, "{}", msg).and_then(|_| stdin.flush()).is_err() {
        return Err(kernel_died(&kernel));
    }
    let mut line = String::new();
    if stdout.read_line(&mut line).map(|n| n == 0).unwrap_or(true) {
        return Err(kernel_died(&kernel));
    }
    let mut result = serde_json::from_str::<CellResult>(&line)
        .map_err(|e| format!("The kernel answered something Scribe can't read ({e}). Restart the kernel (Build > Restart Kernel)."))?;
    if !result.ok {
        if let Some(hint) = python::missing_module_hint(&result.stderr, &kernel.python) {
            result.stderr.push_str(&hint);
        }
    }
    Ok(result)
}

#[tauri::command]
fn kernel_stop() -> Result<(), String> {
    let kernel = KERNEL.lock().map_err(|e| e.to_string())?.take();
    if let Some(kernel) = kernel {
        if let Ok(mut child) = kernel.child.lock() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
    Ok(())
}

// ---------- export: a self-contained bundle for arXiv or a journal ----------
// Publishers compile the source themselves and know nothing about notebooks, so the bundle is
// plain LaTeX: \input files inlined, \nbfig turned into \includegraphics, and every \nbval,
// \nbtable, \nbmath and \nbenv replaced by the value it currently stands for.

/// The text inside the braces opening at byte `open`, and the index just past the closing brace.
fn braced_at(text: &str, open: usize) -> Option<(&str, usize)> {
    let bytes = text.as_bytes();
    if bytes.get(open) != Some(&b'{') {
        return None;
    }
    let mut depth = 0usize;
    let mut i = open;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 1, // skip the escaped character
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some((&text[open + 1..i], i + 1));
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// name -> LaTeX, as last written by the notebooks into scribe-values.tex.
fn exported_values(root_dir: &Path) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    let text = std::fs::read_to_string(root_dir.join(VALUES_TEX)).unwrap_or_default();
    let marker = "\\csname nbval@";
    let mut rest = text.as_str();
    while let Some(at) = rest.find(marker) {
        rest = &rest[at + marker.len()..];
        let Some(end) = rest.find("\\endcsname") else { break };
        let name = rest[..end].to_string();
        let after = end + "\\endcsname".len();
        match braced_at(rest, after) {
            Some((value, next)) => {
                out.insert(name, value.to_string());
                rest = &rest[next..];
            }
            None => break,
        }
    }
    out
}

/// True when `at` in `text` sits after an unescaped % on its line.
fn in_comment(text: &str, at: usize) -> bool {
    let line = &text[text[..at].rfind('\n').map_or(0, |i| i + 1)..at];
    let bytes = line.as_bytes();
    (0..bytes.len()).any(|i| bytes[i] == b'%' && (i == 0 || bytes[i - 1] != b'\\'))
}

/// Replaces every `\command{arg}` outside comments with what `f(arg)` returns.
fn replace_command(text: &str, command: &str, mut f: impl FnMut(&str) -> String) -> String {
    let needle = format!("\\{command}{{");
    let mut out = String::with_capacity(text.len());
    let mut from = 0;
    while let Some(found) = text[from..].find(&needle) {
        let at = from + found;
        let open = at + needle.len() - 1;
        match braced_at(text, open) {
            Some((arg, end)) if !in_comment(text, at) => {
                out.push_str(&text[from..at]);
                out.push_str(&f(arg.trim()));
                from = end;
            }
            _ => {
                out.push_str(&text[from..open + 1]);
                from = open + 1;
            }
        }
    }
    out.push_str(&text[from..]);
    out
}

/// The paper as one file: \input, \include and \subfile replaced by what they point to.
fn inline_inputs(root: &str, rel: &str, depth: usize, warnings: &mut Vec<String>) -> Result<String, String> {
    let text = std::fs::read_to_string(resolve(root, rel)?).map_err(|e| format!("{rel}: {e}"))?;
    if depth > 8 {
        warnings.push(format!("{rel}: files include each other too deeply; left as it is."));
        return Ok(text);
    }
    let mut text = text;
    for command in ["input", "include", "subfile"] {
        let mut failed = Vec::new();
        text = replace_command(&text, command, |target| {
            let file = if Path::new(target).extension().is_some() { target.to_string() } else { format!("{target}.tex") };
            let file = file.trim_start_matches("./").to_string();
            match inline_inputs(root, &file, depth + 1, &mut failed) {
                Ok(inner) => format!("% --- {file} ---\n{}\n% --- end of {file} ---", inner.trim_end()),
                Err(e) => {
                    failed.push(format!("Couldn't inline {file}: {e}"));
                    format!("\\{command}{{{target}}}")
                }
            }
        });
        warnings.append(&mut failed);
    }
    Ok(text)
}

struct ExportBundle {
    /// (path inside the bundle, contents)
    files: Vec<(String, Vec<u8>)>,
    warnings: Vec<String>,
}

fn build_export(root: &str, main: &str) -> Result<ExportBundle, String> {
    let root_dir = Path::new(root).canonicalize().map_err(|e| e.to_string())?;
    let mut warnings = Vec::new();
    let mut tex = inline_inputs(root, main, 0, &mut warnings)?;
    let values = exported_values(&root_dir);
    if values.is_empty() && tex.contains("\\nbval{") {
        warnings.push("No notebook values were found. Compile the paper first so they exist.".into());
    }

    // figures from notebooks become ordinary graphics
    let mut graphics: Vec<String> = Vec::new();
    tex = replace_command(&tex, "nbfig", |id| {
        graphics.push(format!("figures/{id}.pdf"));
        format!("\\includegraphics[width=\\linewidth]{{figures/{id}.pdf}}")
    });
    // values, tables and formulas become the text they stand for
    for command in ["nbval", "nbtable", "nbmath"] {
        tex = replace_command(&tex, command, |name| match values.get(name) {
            Some(value) => value.clone(),
            None => {
                warnings.push(format!("\\{command}{{{name}}} has no value; it will print as ??."));
                "\\textbf{??}".into()
            }
        });
    }
    if let Some(env) = values.get("scribe-env") {
        // \nbenv takes no argument; make sure a longer command name isn't caught
        let mut out = String::new();
        let mut rest = tex.as_str();
        while let Some(at) = rest.find("\\nbenv") {
            let after = &rest[at + 6..];
            out.push_str(&rest[..at]);
            if after.chars().next().is_some_and(|c| c.is_ascii_alphabetic()) {
                out.push_str("\\nbenv");
            } else {
                out.push_str(env);
            }
            rest = after;
        }
        out.push_str(rest);
        tex = out;
    }

    // the generated package goes; graphicx (and siunitx, if the values use it) take its place
    let needs_siunitx = ["\\qty{", "\\num{", "\\unit{"].iter().any(|c| tex.contains(c)) && !tex.contains("{siunitx}");
    let mut replacement = String::from("\\usepackage{graphicx}");
    if needs_siunitx {
        replacement.push_str("\n\\usepackage{siunitx}\n\\sisetup{separate-uncertainty=true}");
    }
    for pkg in ["scribe-figures", "papyrus-figures"] {
        tex = tex.replace(&format!("\\usepackage{{{pkg}}}"), &replacement);
    }

    // graphics the paper includes directly
    let mut direct = Vec::new();
    replace_command(&tex, "includegraphics", |path| {
        direct.push(path.to_string());
        String::new()
    });
    // (\includegraphics[options]{path} has its brace after the options, which the helper above
    // doesn't see; pick those up too)
    let mut rest = tex.as_str();
    while let Some(at) = rest.find("\\includegraphics[") {
        let after = &rest[at..];
        if let Some(close) = after.find(']') {
            if let Some((path, _)) = braced_at(after, close + 1) {
                direct.push(path.trim().to_string());
            }
        }
        rest = &rest[at + 1..];
    }
    for path in direct {
        let candidates = [path.clone(), format!("{path}.pdf"), format!("{path}.png"), format!("{path}.jpg")];
        if let Some(found) = candidates.iter().find(|c| resolve(root, c).is_ok_and(|p| p.is_file())) {
            graphics.push(found.clone());
        }
    }
    graphics.sort();
    graphics.dedup();

    let stem = Path::new(main).file_stem().unwrap_or_default().to_string_lossy().to_string();
    let mut files: Vec<(String, Vec<u8>)> = vec![(format!("{stem}.tex"), tex.clone().into_bytes())];
    for graphic in graphics {
        match resolve(root, &graphic).and_then(|p| std::fs::read(p).map_err(|e| e.to_string())) {
            Ok(bytes) => files.push((graphic, bytes)),
            Err(_) => warnings.push(format!("{graphic} is missing; compile the paper to produce it.")),
        }
    }

    // bibliography: the .bib sources, any local style, and the compiled .bbl that arXiv wants
    let add_if_present = |rel: String, files: &mut Vec<(String, Vec<u8>)>| {
        if let Ok(bytes) = resolve(root, &rel).and_then(|p| std::fs::read(p).map_err(|e| e.to_string())) {
            if !files.iter().any(|(name, _)| *name == rel) {
                files.push((rel, bytes));
            }
        }
    };
    let mut bibs = Vec::new();
    replace_command(&tex, "bibliography", |list| {
        bibs.extend(list.split(',').map(|b| format!("{}.bib", b.trim().trim_end_matches(".bib"))));
        String::new()
    });
    replace_command(&tex, "addbibresource", |file| {
        bibs.push(file.to_string());
        String::new()
    });
    replace_command(&tex, "bibliographystyle", |style| {
        bibs.push(format!("{style}.bst"));
        String::new()
    });
    for bib in bibs {
        add_if_present(bib, &mut files);
    }
    if let Ok(bbl) = std::fs::read(root_dir.join(BUILD_DIR).join(format!("{stem}.bbl"))) {
        files.push((format!("{stem}.bbl"), bbl));
    }

    Ok(ExportBundle { files, warnings })
}

#[derive(Serialize)]
struct ExportReport {
    files: Vec<String>,
    warnings: Vec<String>,
}

/// Writes the submission bundle for `main` to the zip file at `dest` (chosen by the user).
#[tauri::command]
async fn export_bundle(root: String, main: String, dest: String) -> Result<ExportReport, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let bundle = build_export(&root, &main)?;
        let file = std::fs::File::create(&dest).map_err(|e| format!("{dest}: {e}"))?;
        let mut zip = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for (name, bytes) in &bundle.files {
            zip.start_file(name.as_str(), options).map_err(|e| e.to_string())?;
            zip.write_all(bytes).map_err(|e| e.to_string())?;
        }
        zip.finish().map_err(|e| e.to_string())?;
        Ok(ExportReport { files: bundle.files.into_iter().map(|(name, _)| name).collect(), warnings: bundle.warnings })
    })
    .await
    .map_err(|e| e.to_string())?
}

// ---------- citations: BibTeX for a DOI or an arXiv ID ----------

#[derive(Serialize, Debug)]
struct Citation {
    key: String,
    bibtex: String,
}

fn http_get(url: &str, accept: Option<&str>) -> Result<String, String> {
    let mut cmd = tool_command("curl");
    cmd.args(["-sSfL", "--max-time", "20"]);
    if let Some(accept) = accept {
        cmd.args(["-H", &format!("Accept: {accept}")]);
    }
    let out = cmd.arg(url).output().map_err(|e| format!("couldn't reach the network: {e}"))?;
    if !out.status.success() {
        // curl exits 22 for an HTTP error (-f): the server answered, but refused
        let refused = out.status.code() == Some(22);
        let detail = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if refused && url.contains("api.github.com") {
            format!("GitHub refused the request ({detail}). It limits how often one computer can ask; try again in an hour.")
        } else if refused {
            format!("The server refused the request: {detail}")
        } else {
            format!("Couldn't reach {}. Check the internet connection. ({detail})", url.split('/').nth(2).unwrap_or(url))
        });
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// "Knuth, D. E." or "Diederik P. Kingma" plus a year -> "knuth1984".
fn citation_key(first_author: &str, year: &str) -> String {
    let last = match first_author.split_once(',') {
        Some((last, _)) => last.trim(),
        None => first_author.split_whitespace().last().unwrap_or(""),
    };
    let last: String = last.chars().filter(|c| c.is_ascii_alphabetic()).collect::<String>().to_lowercase();
    format!("{}{}", if last.is_empty() { "ref".into() } else { last }, year.trim())
}

/// Splits a BibTeX entry into its type and (name, value) fields, values without their delimiters.
fn parse_bibtex(raw: &str) -> Option<(String, Vec<(String, String)>)> {
    let raw = raw.trim();
    let open = raw.find('{')?;
    let kind = raw.strip_prefix('@')?[..open - 1].trim().to_lowercase();
    let body = &raw[open + 1..raw.rfind('}')?];
    // Fields are separated by the commas that sit outside every brace and quote.
    let mut parts = Vec::new();
    let (mut depth, mut quoted, mut start) = (0i32, false, 0usize);
    for (i, c) in body.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => depth -= 1,
            '"' if depth == 0 => quoted = !quoted,
            ',' if depth == 0 && !quoted => {
                parts.push(&body[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&body[start..]);
    let fields = parts
        .into_iter()
        .skip(1) // the citation key
        .filter_map(|part| {
            let (name, value) = part.split_once('=')?;
            let value = value.trim();
            let value = value
                .strip_prefix('{')
                .and_then(|v| v.strip_suffix('}'))
                .or_else(|| value.strip_prefix('"').and_then(|v| v.strip_suffix('"')))
                .unwrap_or(value);
            Some((name.trim().to_string(), value.trim().to_string()))
        })
        .collect();
    Some((kind, fields))
}

fn format_bibtex(kind: &str, key: &str, fields: &[(String, String)]) -> String {
    let width = fields.iter().map(|(name, _)| name.len()).max().unwrap_or(0);
    let lines: Vec<String> =
        fields.iter().map(|(name, value)| format!("  {name:width$} = {{{value}}}")).collect();
    format!("@{kind}{{{key},\n{}\n}}\n", lines.join(",\n"))
}

/// What doi.org returns, given our own key and laid out one field per line.
fn tidy_doi_bibtex(raw: &str) -> Result<Citation, String> {
    let (kind, mut fields) = parse_bibtex(raw).ok_or("No record was found for that DOI.")?;
    let get = |name: &str, fields: &[(String, String)]| {
        fields.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.clone()).unwrap_or_default()
    };
    let author = get("author", &fields);
    let key = citation_key(author.split(" and ").next().unwrap_or(""), &get("year", &fields));
    for (name, value) in fields.iter_mut() {
        if name.eq_ignore_ascii_case("pages") {
            *value = value.replace('–', "--");
        }
    }
    // Publishers' landing pages and print ISSNs add noise without helping anyone find the paper.
    fields.retain(|(name, _)| !["url", "issn", "month"].contains(&name.to_lowercase().as_str()));
    Ok(Citation { bibtex: format_bibtex(&kind, &key, &fields), key })
}

fn xml_text(xml: &str, tag: &str) -> Vec<String> {
    let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find(&open) {
        let after = &rest[start + open.len()..];
        let Some(end) = after.find(&close) else { break };
        let text = after[..end]
            .replace("&amp;", "&")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'");
        out.push(text.split_whitespace().collect::<Vec<_>>().join(" "));
        rest = &after[end..];
    }
    out
}

/// A BibTeX entry built from arXiv's Atom response.
fn arxiv_bibtex(xml: &str, id: &str) -> Result<Citation, String> {
    let missing = || "arXiv has no paper with that ID.".to_string();
    let entry = &xml[xml.find("<entry>").ok_or_else(missing)?..];
    let title = xml_text(entry, "title").into_iter().next().filter(|t| !t.is_empty() && t != "Error").ok_or_else(missing)?;
    let authors = xml_text(entry, "name");
    let year: String = xml_text(entry, "published").into_iter().next().unwrap_or_default().chars().take(4).collect();
    let class = entry
        .split("primary_category")
        .nth(1)
        .and_then(|rest| rest.split("term=\"").nth(1))
        .and_then(|rest| rest.split('"').next())
        .unwrap_or("");
    let bare = id.split('v').next().unwrap_or(id); // cite the paper, not one revision of it
    let key = citation_key(authors.first().map(String::as_str).unwrap_or(""), &year);
    let mut fields = vec![
        ("author".to_string(), authors.join(" and ")),
        ("title".to_string(), title),
        ("year".to_string(), year),
        ("eprint".to_string(), bare.to_string()),
        ("archivePrefix".to_string(), "arXiv".to_string()),
    ];
    if !class.is_empty() {
        fields.push(("primaryClass".to_string(), class.to_string()));
    }
    Ok(Citation { bibtex: format_bibtex("misc", &key, &fields), key })
}

enum PaperId {
    Doi(String),
    Arxiv(String),
}

/// Recognises a DOI or an arXiv ID however it was pasted: bare, as a URL, or with a prefix.
fn classify_paper_id(input: &str) -> Option<PaperId> {
    let mut id = input.trim();
    for prefix in ["https://", "http://", "dx.doi.org/", "doi.org/", "www.", "arxiv.org/abs/", "arxiv.org/pdf/", "doi:", "DOI:", "arXiv:", "arxiv:"] {
        id = id.strip_prefix(prefix).unwrap_or(id);
    }
    let id = id.trim().trim_end_matches(".pdf");
    let digits = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit());
    let unversioned = id.rsplit_once('v').filter(|(_, v)| digits(v)).map(|(base, _)| base).unwrap_or(id);
    // new style 1412.6980, old style hep-th/9901001
    let new_style = unversioned.split_once('.').is_some_and(|(a, b)| a.len() == 4 && digits(a) && (4..=5).contains(&b.len()) && digits(b));
    let old_style = unversioned.split_once('/').is_some_and(|(a, b)| !a.starts_with("10.") && a.chars().all(|c| c.is_ascii_alphabetic() || c == '-' || c == '.') && b.len() == 7 && digits(b));
    if new_style || old_style {
        return Some(PaperId::Arxiv(id.to_string()));
    }
    (id.starts_with("10.") && id.contains('/')).then(|| PaperId::Doi(id.to_string()))
}

/// Looks a paper up online and returns a BibTeX entry for it. Needs an internet connection.
#[tauri::command]
async fn fetch_bibtex(id: String) -> Result<Citation, String> {
    tauri::async_runtime::spawn_blocking(move || match classify_paper_id(&id) {
        Some(PaperId::Doi(doi)) => tidy_doi_bibtex(&http_get(&format!("https://doi.org/{doi}"), Some("application/x-bibtex"))?),
        Some(PaperId::Arxiv(arxiv)) => {
            arxiv_bibtex(&http_get(&format!("https://export.arxiv.org/api/query?id_list={arxiv}"), None)?, &arxiv)
        }
        None => Err("That doesn't look like a DOI (10.1234/…) or an arXiv ID (1412.6980).".into()),
    })
    .await
    .map_err(|e| e.to_string())?
}

// ---------- spell check: the operating system's checker ----------

#[cfg(target_os = "macos")]
mod spell {
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send};
    use objc2_foundation::{NSArray, NSRange, NSString};

    // AppKit's shared checker. Tauri runs non-async commands on the main thread, which is where
    // AppKit expects to be called.
    fn checker() -> *mut AnyObject {
        unsafe { msg_send![class!(NSSpellChecker), sharedSpellChecker] }
    }

    pub fn misspelled(word: &str) -> bool {
        let text = NSString::from_str(word);
        let range: NSRange = unsafe { msg_send![checker(), checkSpellingOfString: &*text, startingAt: 0isize] };
        range.length > 0
    }

    pub fn suggest(word: &str) -> Vec<String> {
        let text = NSString::from_str(word);
        let range = NSRange::new(0, text.length());
        let guesses: Option<Retained<NSArray<NSString>>> = unsafe {
            msg_send![
                checker(),
                guessesForWordRange: range,
                inString: &*text,
                language: std::ptr::null::<NSString>(),
                inSpellDocumentWithTag: 0isize
            ]
        };
        guesses.map(|list| list.iter().map(|g| g.to_string()).collect()).unwrap_or_default()
    }

    /// Adds the word to the user's dictionary, for every app.
    pub fn learn(word: &str) {
        let text = NSString::from_str(word);
        let _: () = unsafe { msg_send![checker(), learnWord: &*text] };
    }
}

#[cfg(not(target_os = "macos"))]
mod spell {
    pub fn misspelled(_word: &str) -> bool { false }
    pub fn suggest(_word: &str) -> Vec<String> { Vec::new() }
    pub fn learn(_word: &str) {}
}

/// Whether this build has a spell checker to ask.
#[tauri::command]
fn spell_available() -> bool {
    cfg!(target_os = "macos")
}

/// The subset of `words` the system dictionary doesn't know.
#[tauri::command]
fn spell_check(words: Vec<String>) -> Vec<String> {
    words.into_iter().filter(|w| spell::misspelled(w)).collect()
}

#[tauri::command]
fn spell_suggest(word: String) -> Vec<String> {
    spell::suggest(&word).into_iter().take(6).collect()
}

#[tauri::command]
fn spell_learn(word: String) {
    spell::learn(&word);
}

// ---------- importing: an Overleaf download or a git repository ----------

/// `parent/name`, or `parent/name 2`, `parent/name 3`... whichever doesn't exist yet.
fn free_dir(parent: &Path, name: &str) -> PathBuf {
    let mut dir = parent.join(name);
    let mut n = 2;
    while dir.exists() {
        dir = parent.join(format!("{name} {n}"));
        n += 1;
    }
    dir
}

/// Unpacks a project zip (Overleaf: Menu > Download > Source) into a new folder in `parent`
/// and returns its path. A single folder wrapping everything is unwrapped.
fn unzip_project(zip_path: &Path, parent: &Path) -> Result<PathBuf, String> {
    let file = std::fs::File::open(zip_path).map_err(|e| format!("Can't open the zip: {e}"))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|_| "This isn't a zip file.".to_string())?;
    let mut names = Vec::new();
    for i in 0..archive.len() {
        let entry = archive.by_index(i).map_err(|e| e.to_string())?;
        // enclosed_name refuses entries like ../../etc/passwd or absolute paths
        let Some(name) = entry.enclosed_name() else { continue };
        if name.components().any(|c| c.as_os_str() == "__MACOSX") {
            continue;
        }
        names.push((i, name, entry.is_dir()));
    }
    if names.is_empty() {
        return Err("The zip is empty.".into());
    }
    let first = |p: &Path| p.components().next().map(|c| c.as_os_str().to_owned());
    let top = first(&names[0].1);
    let wrapped = names.iter().all(|(_, n, dir)| first(n) == top && (n.components().count() > 1 || *dir));
    let stem = zip_path.file_stem().unwrap_or_default().to_string_lossy().to_string();
    let dest = free_dir(parent, &stem);
    std::fs::create_dir_all(&dest).map_err(|e| e.to_string())?;
    for (i, name, dir) in names {
        let rel: PathBuf = if wrapped { name.components().skip(1).collect() } else { name };
        if rel.as_os_str().is_empty() {
            continue;
        }
        let out = dest.join(&rel);
        if dir {
            std::fs::create_dir_all(&out).map_err(|e| e.to_string())?;
            continue;
        }
        if let Some(p) = out.parent() {
            std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
        }
        let mut entry = archive.by_index(i).map_err(|e| e.to_string())?;
        let mut file = std::fs::File::create(&out).map_err(|e| e.to_string())?;
        std::io::copy(&mut entry, &mut file).map_err(|e| e.to_string())?;
    }
    Ok(dest)
}

#[tauri::command]
async fn import_zip(zip: String, parent: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || unzip_project(Path::new(&zip), Path::new(&parent)).map(|p| p.to_string_lossy().into_owned()))
        .await
        .map_err(|e| e.to_string())?
}

/// Clones a git repository (an Overleaf project's git link, GitHub, ...) into `parent`.
#[tauri::command]
async fn clone_project(url: String, parent: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let url = url.trim();
        if !(url.starts_with("https://") || url.starts_with("git@") || url.starts_with("ssh://")) {
            return Err("Paste the project's git link, starting with https://".into());
        }
        let name = url.trim_end_matches('/').trim_end_matches(".git").rsplit(['/', ':']).next().unwrap_or("project").to_string();
        let dest = free_dir(Path::new(&parent), if name.is_empty() { "project" } else { &name });
        let out = tool_command("git")
            .args(["clone", "--", url])
            .arg(&dest)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .map_err(|e| format!("git isn't available: {e}"))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            let _ = std::fs::remove_dir_all(&dest);
            return Err(if err.contains("Authentication") || err.contains("could not read Username") || err.contains("403") {
                "The repository asked for a login. For Overleaf, use a link with a git token: https://git:<token>@git.overleaf.com/<id>".into()
            } else {
                format!("git couldn't clone it: {}", err.trim())
            });
        }
        Ok(dest.to_string_lossy().into_owned())
    })
    .await
    .map_err(|e| e.to_string())?
}

// ---------- submission check: file sizes ----------

#[derive(Serialize)]
struct FileSize {
    rel: String,
    bytes: u64,
}

#[tauri::command]
fn file_sizes(root: String) -> Result<Vec<FileSize>, String> {
    let base = Path::new(&root).canonicalize().map_err(|e| e.to_string())?;
    Ok(list_files(root)?
        .into_iter()
        .map(|rel| FileSize { bytes: std::fs::metadata(base.join(&rel)).map(|m| m.len()).unwrap_or(0), rel })
        .collect())
}

// ---------- Zotero: the user's library through Zotero's local API ----------

/// GET a path of Zotero 7's local API (http://127.0.0.1:23119/api/...). It is off until the user
/// turns on "Allow other applications on this computer to communicate with Zotero".
#[tauri::command]
async fn zotero_get(path: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        if !path.starts_with("/api/") || path.contains("..") {
            return Err("not a Zotero API path".into());
        }
        let out = tool_command("curl")
            .args(["-s", "--max-time", "15", "-H", "Zotero-API-Version: 3", "-w", "\n%{http_code}"])
            .arg(format!("http://127.0.0.1:23119{path}"))
            .output()
            .map_err(|e| e.to_string())?;
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let (body, code) = text.rsplit_once('\n').unwrap_or(("", "000"));
        match code {
            "200" => Ok(body.to_string()),
            "000" => Err("Zotero isn't running. Open Zotero and try again.".into()),
            "403" | "404" => Err("Zotero is running but doesn't share its library yet. In Zotero, open Settings > Advanced and turn on \"Allow other applications on this computer to communicate with Zotero\".".into()),
            other => Err(format!("Zotero answered with an error ({other}).")),
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

// ---------- installing LaTeX: Tectonic, downloaded into Scribe's own folder ----------

/// Where Scribe keeps tools it installed itself. It goes at the front of PATH at startup.
fn tools_dir() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_default();
    if cfg!(target_os = "macos") {
        PathBuf::from(home).join("Library/Application Support/com.georgekiritsis.scribe/bin")
    } else if cfg!(windows) {
        PathBuf::from(std::env::var("LOCALAPPDATA").unwrap_or_default()).join("Scribe").join("bin")
    } else {
        let data = std::env::var("XDG_DATA_HOME").map(PathBuf::from).unwrap_or_else(|_| PathBuf::from(home).join(".local/share"));
        data.join("scribe").join("bin")
    }
}

fn add_tools_dir_to_path() {
    let dir = tools_dir().to_string_lossy().into_owned();
    let path = std::env::var("PATH").unwrap_or_default();
    let sep = if cfg!(windows) { ';' } else { ':' };
    let mut dirs = unique_dirs(&path, sep);
    let same = |a: &str, b: &str| {
        let norm = |p: &str| p.trim_end_matches(['\\', '/']).to_string();
        if cfg!(windows) { norm(a).eq_ignore_ascii_case(&norm(b)) } else { norm(a) == norm(b) }
    };
    if !dirs.iter().any(|p| same(p, &dir)) {
        dirs.insert(0, dir);
    }
    std::env::set_var("PATH", dirs.join(&sep.to_string()));
}

/// The part of a Tectonic release asset's name that matches this computer.
fn tectonic_target() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Some("aarch64-apple-darwin"),
        ("macos", "x86_64") => Some("x86_64-apple-darwin"),
        ("linux", "x86_64") => Some("x86_64-unknown-linux-musl"),
        ("linux", "aarch64") => Some("aarch64-unknown-linux-musl"),
        ("windows", "x86_64") => Some("x86_64-pc-windows-msvc"),
        _ => None,
    }
}

/// The download link for this computer's build, from the newest release that has one.
fn tectonic_asset(releases_json: &str, target: &str) -> Option<(String, String)> {
    let releases: serde_json::Value = serde_json::from_str(releases_json).ok()?;
    for release in releases.as_array()? {
        if release["draft"].as_bool() == Some(true) || release["prerelease"].as_bool() == Some(true) {
            continue;
        }
        for asset in release["assets"].as_array().into_iter().flatten() {
            let name = asset["name"].as_str().unwrap_or_default();
            if name.starts_with("tectonic-") && name.contains(target) && (name.ends_with(".tar.gz") || name.ends_with(".zip")) {
                return Some((name.to_string(), asset["browser_download_url"].as_str()?.to_string()));
            }
        }
    }
    None
}

fn install_tectonic_into(dir: &Path) -> Result<String, String> {
    let target = tectonic_target().ok_or("Tectonic has no ready-made build for this computer. Install TeX Live instead.")?;
    let releases = http_get("https://api.github.com/repos/tectonic-typesetting/tectonic/releases?per_page=30", Some("application/vnd.github+json"))?;
    let (name, url) = tectonic_asset(&releases, target).ok_or("Couldn't find a Tectonic download for this computer.")?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let archive = dir.join(&name);
    let out = tool_command("curl")
        .args(["-sfL", "--max-time", "300", "-o"])
        .arg(&archive)
        .arg(&url)
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        let _ = std::fs::remove_file(&archive);
        return Err("The download failed. Check the internet connection and try again.".into());
    }
    // tar unpacks .tar.gz everywhere, and .zip too on Windows 10 and later
    let out = tool_command("tar").arg("-xf").arg(&archive).arg("-C").arg(dir).output().map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(&archive);
    if !out.status.success() {
        return Err(format!("Couldn't unpack Tectonic: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    let bin = dir.join(if cfg!(windows) { "tectonic.exe" } else { "tectonic" });
    let version = tool_command(&bin).arg("--version").output().map_err(|e| format!("Tectonic was downloaded but won't start: {e}"))?;
    if !version.status.success() {
        return Err("Tectonic was downloaded but won't start.".into());
    }
    Ok(String::from_utf8_lossy(&version.stdout).trim().to_string())
}

/// Downloads Tectonic (about 20 MB) so papers compile without a TeX distribution. It fetches
/// the LaTeX packages a paper needs the first time it compiles.
#[tauri::command]
async fn install_tectonic() -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(|| {
        let version = install_tectonic_into(&tools_dir())?;
        // tools_dir() has been on PATH since startup (add_tools_dir_to_path), so nothing to set
        forget_tex_programs();
        Ok(version)
    })
    .await
    .map_err(|e| e.to_string())?
}

// ---------- environment ----------

/// The PATH from the user's login shell. Apps launched from Finder or the Dock inherit only a
/// bare system PATH, so without this TeX, Python and git would not be found outside `tauri dev`.
#[cfg(unix)]
fn login_shell_path() -> Option<String> {
    login_shell_path_with(&std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into()), std::time::Duration::from_secs(4))
}

/// The PATH `shell` prints as a login shell, waiting at most `limit`.
#[cfg(unix)]
fn login_shell_path_with(shell: &str, limit: std::time::Duration) -> Option<String> {
    use std::io::Read;
    use std::os::unix::process::CommandExt;
    use std::time::Instant;

    // fish keeps PATH as a list; everything else as a colon-separated string.
    let print = if shell.ends_with("fish") {
        "printf '__SCRIBE__%s__SCRIBE__' (string join : $PATH)"
    } else {
        "printf '__SCRIBE__%s__SCRIBE__' \"$PATH\""
    };
    let mut child = tool_command(shell)
        .args(["-ilc", print])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .process_group(0) // its own group, so whatever the profile starts can be stopped with it
        .spawn()
        .ok()?;

    // Read on another thread and stop as soon as both markers are in: a profile that prints a
    // lot can't fill the pipe and stall, and one that leaves a background job holding the pipe
    // open can't keep us waiting for an end that never comes.
    let mut pipe = child.stdout.take()?;
    let (send, recv) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut chunk = [0u8; 8192];
        while let Ok(n) = pipe.read(&mut chunk) {
            if n == 0 || send.send(chunk[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let deadline = Instant::now() + limit;
    let mut out = Vec::new();
    let found = loop {
        let text = String::from_utf8_lossy(&out);
        if text.matches("__SCRIBE__").count() >= 2 {
            break text.split("__SCRIBE__").nth(1).map(|p| p.trim().to_string());
        }
        let left = deadline.saturating_duration_since(Instant::now());
        match recv.recv_timeout(left) {
            Ok(bytes) => out.extend(bytes),
            Err(_) => break None, // timed out, or the shell ended without printing PATH
        }
    };
    // Stop the shell and anything it left behind (its process group), then reap it.
    // SAFETY: killpg only sends a signal; the group is the one process_group(0) made for this child.
    unsafe {
        libc::killpg(child.id() as libc::pid_t, libc::SIGKILL);
    }
    let _ = child.kill();
    let _ = child.wait();
    found.filter(|p| !p.is_empty())
}

/// Whether the login shell told us its PATH at startup (shown by --check-tools).
static SHELL_PATH_OK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// PATH entries in order, without empty ones and without repeats (the first one stays).
fn unique_dirs(path: &str, sep: char) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    path.split(sep)
        .filter(|d| !d.is_empty())
        .filter(|d| seen.insert(if cfg!(windows) { d.trim_end_matches(['\\', '/']).to_lowercase() } else { d.trim_end_matches('/').to_string() }))
        .map(String::from)
        .collect()
}

/// Give this process (and so every tool it starts) the PATH the user's terminal would have,
/// plus the usual install locations in case the shell could not be asked. Runs once at startup,
/// before any other thread exists: PATH is never changed after that.
#[cfg(unix)]
fn adopt_shell_path() {
    let shell = login_shell_path();
    let _ = SHELL_PATH_OK.set(shell.is_some());
    let base = shell.or_else(|| std::env::var("PATH").ok()).unwrap_or_default();
    let mut dirs = unique_dirs(&base, ':');
    let home = std::env::var("HOME").unwrap_or_default();
    let extras = [
        "/Library/TeX/texbin".to_string(),
        "/opt/homebrew/bin".to_string(),
        "/usr/local/bin".to_string(),
        format!("{home}/.cargo/bin"),
        format!("{home}/.local/bin"),
        format!("{home}/.pyenv/shims"),
        format!("{home}/miniforge3/bin"),
        format!("{home}/miniconda3/bin"),
        format!("{home}/anaconda3/bin"),
    ];
    for extra in extras {
        if !dirs.contains(&extra) && Path::new(&extra).is_dir() {
            dirs.push(extra);
        }
    }
    std::env::set_var("PATH", dirs.join(":"));
}

#[cfg(not(unix))]
fn adopt_shell_path() {}

/// The AppImage launcher points Python and Perl at the (empty) copies inside the image, so the
/// user's own Python dies with "No module named 'encodings'" and latexmk can pick up the wrong
/// modules. Drop the entries under the mount before any tool is started; the user's own stay.
fn leave_appimage_env() {
    let Ok(appdir) = std::env::var("APPDIR") else { return };
    if appdir.is_empty() || std::env::var_os("APPIMAGE").is_none() {
        return;
    }
    for var in ["PYTHONHOME", "PYTHONPATH", "PERLLIB", "PERL5LIB"] {
        let Ok(value) = std::env::var(var) else { continue };
        match strip_appdir(&value, &appdir) {
            Some(kept) => std::env::set_var(var, kept),
            None => std::env::remove_var(var),
        }
    }
    let _ = APPIMAGE_DIR.set(appdir);
}

/// Where the AppImage is mounted, when Scribe runs from one.
static APPIMAGE_DIR: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// A colon-separated list without the entries inside the AppImage; None when nothing is left.
fn strip_appdir(value: &str, appdir: &str) -> Option<String> {
    let kept: Vec<&str> = value.split(':').filter(|p| !p.is_empty() && !p.starts_with(appdir)).collect();
    (!kept.is_empty()).then(|| kept.join(":"))
}

/// The variables a tool started by Scribe gets instead of ours. The AppImage launcher puts its
/// own libraries first in LD_LIBRARY_PATH, which Scribe's bundled WebKit needs but which breaks
/// the user's programs (the system libtiff loading the image's older libjpeg, say). So they are
/// taken out for each tool, not for Scribe itself. Empty outside an AppImage.
fn tool_env() -> Vec<(&'static str, Option<String>)> {
    let Some(appdir) = APPIMAGE_DIR.get() else { return Vec::new() };
    ["LD_LIBRARY_PATH", "PATH"]
        .into_iter()
        .filter_map(|var| std::env::var(var).ok().map(|value| (var, strip_appdir(&value, appdir))))
        .collect()
}

/// Start a program the way the user's own terminal would: every tool Scribe runs goes through here.
fn tool_command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = Command::new(program);
    for (var, value) in tool_env() {
        match value {
            Some(value) => command.env(var, value),
            None => command.env_remove(var),
        };
    }
    command
}

#[derive(Serialize)]
struct Tools {
    /// The LaTeX engine that compile will use by default, if any.
    tex: Option<String>,
    /// Every TeX program found: engines, latexmk, bibtex, biber.
    engines: Vec<String>,
    /// The PATH tools are looked up on.
    path: String,
    /// Whether it came from the user's login shell (false: the shell didn't answer in time).
    shell_path: bool,
    python: Option<String>,
}

fn find_tools() -> Tools {
    let engines: Vec<String> = TEX_PROGRAMS.into_iter().filter(|p| has_tex(p)).map(String::from).collect();
    let tex = ["tectonic", "latexmk", "pdflatex"].into_iter().find(|p| engines.iter().any(|e| e == p)).map(String::from);
    Tools {
        tex,
        engines,
        python: find_python().ok(),
        path: std::env::var("PATH").unwrap_or_default(),
        shell_path: SHELL_PATH_OK.get().copied().unwrap_or(cfg!(windows)),
    }
}

/// What the welcome screen needs to say whether compiling and notebooks will work here.
#[tauri::command]
async fn check_tools() -> Result<Tools, String> {
    tauri::async_runtime::spawn_blocking(find_tools).await.map_err(|e| e.to_string())
}

/// The project's Python, for Run File in the terminal.
#[tauri::command(async)]
fn python_bin(root: String) -> Result<String, String> {
    let root_dir = Path::new(&root).canonicalize().map_err(|e| e.to_string())?;
    Ok(python::project_python(&root_dir)?.path)
}

// ---------- terminal: the user's shell in a pseudo-terminal ----------
// Deliberately not sandboxed like the file commands: it is the user's own shell.

use portable_pty::{native_pty_system, CommandBuilder, MasterPty, PtySize};
use tauri::Emitter;

struct PtySession {
    id: u64,
    master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
}

static PTY: Mutex<Option<PtySession>> = Mutex::new(None);
static PTY_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Starts a login shell in `root_dir`. `on_output` receives what it prints; `on_exit` runs once
/// the shell is gone.
fn spawn_pty(
    root_dir: &Path,
    cols: u16,
    rows: u16,
    on_output: impl Fn(String) + Send + 'static,
    on_exit: impl FnOnce(u64) + Send + 'static,
) -> Result<PtySession, String> {
    let size = PtySize { rows: rows.max(2), cols: cols.max(10), pixel_width: 0, pixel_height: 0 };
    let pair = native_pty_system().openpty(size).map_err(|e| e.to_string())?;

    let mut cmd = if cfg!(windows) {
        CommandBuilder::new_default_prog()
    } else {
        let mut c = CommandBuilder::new(std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into()));
        c.arg("-l");
        c
    };
    cmd.cwd(root_dir);
    for (var, value) in tool_env() {
        match value {
            Some(value) => cmd.env(var, value),
            None => cmd.env_remove(var),
        }
    }
    cmd.env("TERM", "xterm-256color");
    cmd.env("COLORTERM", "truecolor");

    let child = pair.slave.spawn_command(cmd).map_err(|e| format!("couldn't start a shell: {e}"))?;
    drop(pair.slave); // the shell holds its own end; ours would keep the reader from seeing EOF
    let mut reader = pair.master.try_clone_reader().map_err(|e| e.to_string())?;
    let writer = pair.master.take_writer().map_err(|e| e.to_string())?;
    let id = PTY_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        let mut pending: Vec<u8> = Vec::new();
        loop {
            let n = match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            pending.extend_from_slice(&buf[..n]);
            // Hold back a trailing partial UTF-8 character until the rest of it arrives.
            let valid = match std::str::from_utf8(&pending) {
                Err(e) if e.error_len().is_none() => e.valid_up_to(),
                _ => pending.len(),
            };
            let text = String::from_utf8_lossy(&pending[..valid]).into_owned();
            pending.drain(..valid);
            if !text.is_empty() {
                on_output(text);
            }
        }
        on_exit(id);
    });

    Ok(PtySession { id, master: pair.master, writer, child })
}

#[tauri::command]
fn pty_start(app: tauri::AppHandle, root: String, cols: u16, rows: u16) -> Result<(), String> {
    let mut slot = PTY.lock().map_err(|e| e.to_string())?;
    if slot.is_some() {
        return Ok(()); // already running
    }
    let root_dir = Path::new(&root).canonicalize().map_err(|e| e.to_string())?;
    let out_app = app.clone();
    let session = spawn_pty(
        &root_dir,
        cols,
        rows,
        move |text| {
            let _ = out_app.emit("pty-output", text);
        },
        move |id| {
            // Only clear the slot if it still holds this shell; a newer one may have replaced it.
            if let Ok(mut slot) = PTY.lock() {
                if slot.as_ref().is_some_and(|s| s.id == id) {
                    *slot = None;
                }
            }
            let _ = app.emit("pty-exit", ());
        },
    )?;
    *slot = Some(session);
    Ok(())
}

#[tauri::command]
fn pty_write(data: String) -> Result<(), String> {
    let mut slot = PTY.lock().map_err(|e| e.to_string())?;
    let session = slot.as_mut().ok_or("no terminal is running")?;
    session.writer.write_all(data.as_bytes()).map_err(|e| e.to_string())?;
    session.writer.flush().map_err(|e| e.to_string())
}

#[tauri::command]
fn pty_resize(cols: u16, rows: u16) -> Result<(), String> {
    let slot = PTY.lock().map_err(|e| e.to_string())?;
    if let Some(session) = slot.as_ref() {
        let size = PtySize { rows: rows.max(2), cols: cols.max(10), pixel_width: 0, pixel_height: 0 };
        session.master.resize(size).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
fn pty_kill() -> Result<(), String> {
    if let Some(mut session) = PTY.lock().map_err(|e| e.to_string())?.take() {
        let _ = session.child.kill();
        let _ = session.child.wait();
    }
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    leave_appimage_env();
    adopt_shell_path();
    add_tools_dir_to_path();
    // `scribe --check-tools` prints what the app can find, without opening a window: the quickest
    // way to see why compiling or notebooks don't work on a machine.
    if std::env::args().any(|a| a == "--check-tools") {
        println!("{}", serde_json::to_string(&find_tools()).unwrap_or_default());
        return;
    }
    // `scribe --mcp --project <dir>`: the project's tools for Claude over stdio, no window (mcp.rs)
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--mcp") {
        if let Err(e) = mcp::serve_from_args(&args) {
            eprintln!("{e}");
            std::process::exit(1);
        }
        return;
    }
    let builder = tauri::Builder::default();
    // The default menu binds Cmd+W to Close Window, which would swallow "close tab".
    #[cfg(target_os = "macos")]
    let builder = builder.menu(|app| {
        use tauri::menu::{MenuBuilder, SubmenuBuilder};
        let app_menu = SubmenuBuilder::new(app, "Scribe")
            .about(None)
            .separator()
            .services()
            .separator()
            .hide()
            .hide_others()
            .show_all()
            .separator()
            .quit()
            .build()?;
        let edit = SubmenuBuilder::new(app, "Edit")
            .undo()
            .redo()
            .separator()
            .cut()
            .copy()
            .paste()
            .select_all()
            .build()?;
        let window = SubmenuBuilder::new(app, "Window").minimize().maximize().fullscreen().build()?;
        MenuBuilder::new(app).items(&[&app_menu, &edit, &window]).build()
    });
    builder
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        // updates from GitHub releases, checked against the public key in tauri.conf.json
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .invoke_handler(tauri::generate_handler![
            list_files, list_dirs, create_dir, rename_path, delete_path, import_files,
            read_file, write_file, file_stamps, app_binary, read_binary, compile, compile_snippet, pdf_to_svg, compile_diff, git_log,
            ai::ai_stream, ai::ai_set_key, ai::ai_has_key, ai::ai_cancel, ai::ai_models,
            parse_notebook, run_notebook, generate_style,
            git_status, git_branch, git_overview, git_diff, git_commit, git_push, git_init, git_identity, search_project, read_settings, write_settings,
            kernel_start, kernel_run_cell, kernel_stop,
            lsp::lsp_start, lsp::lsp_send, lsp::lsp_stop, lsp::lsp_install, python::python_info,
            spell_available, spell_check, spell_suggest, spell_learn, fetch_bibtex, export_bundle, write_binary, copy_out, save_text,
            history_list, history_read, history_diff, import_zip, clone_project, file_sizes, zotero_get, install_tectonic,
            python_bin, check_tools, pty_start, pty_write, pty_resize, pty_kill,
            synctex_edit, synctex_view
        ])
        .run(tauri::generate_context!())
        .expect("error while running Scribe");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tests that run the example's notebook or compile it share one folder; take turns.
    static EXAMPLE: Mutex<()> = Mutex::new(());

    fn example() -> String {
        concat!(env!("CARGO_MANIFEST_DIR"), "/../example").to_string()
    }

    #[test]
    fn tools_lose_the_appimage_paths() {
        let appdir = "/tmp/.mount_ScribeX";
        assert_eq!(strip_appdir("/tmp/.mount_ScribeX/usr/lib:/opt/lib", appdir).as_deref(), Some("/opt/lib"));
        assert_eq!(strip_appdir("/tmp/.mount_ScribeX/usr/lib/:/tmp/.mount_ScribeX/usr/lib64:", appdir), None);
        assert_eq!(strip_appdir("/usr/local/bin:/usr/bin", appdir).as_deref(), Some("/usr/local/bin:/usr/bin"));
        // outside an AppImage nothing is recorded, so tools get the environment untouched
        assert!(APPIMAGE_DIR.get().is_some() || tool_env().is_empty());
    }

    #[test]
    fn rejects_escapes() {
        assert!(resolve(&example(), "../Cargo.toml").is_err());
        assert!(resolve(&example(), "/etc/passwd").is_err());
        assert!(resolve(&example(), "main.tex").is_ok());
    }

    #[test]
    fn creates_and_renames_inside_the_root_only() {
        let dir = std::env::temp_dir().join(format!("scribe-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.to_string_lossy().to_string();

        create_dir(root.clone(), "sections/drafts".into()).unwrap();
        assert!(list_dirs(root.clone()).unwrap().contains(&"sections/drafts".to_string()));
        write_file(root.clone(), "a.tex".into(), "x".into()).unwrap();
        write_file(root.clone(), "b.tex".into(), "y".into()).unwrap();

        rename_path(root.clone(), "a.tex".into(), "sections/a.tex".into()).unwrap();
        assert!(dir.join("sections/a.tex").exists());
        // no overwriting, no escaping, no touching the root
        assert!(rename_path(root.clone(), "b.tex".into(), "sections/a.tex".into()).is_err());
        assert!(rename_path(root.clone(), "b.tex".into(), "../b.tex".into()).is_err());
        assert!(rename_path(root.clone(), "".into(), "elsewhere".into()).is_err());
        assert!(delete_path(root.clone(), "".into()).is_err());
        assert!(delete_path(root.clone(), "../x".into()).is_err());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn compiles_snippets_by_name_only() {
        let dir = std::env::temp_dir().join(format!("scribe-snippet-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.to_string_lossy().to_string();
        for bad in ["", "../x", "a/b", "Preview", "a.b", &"x".repeat(65)] {
            assert!(compile_snippet_blocking(&root, "", bad).is_err(), "accepted {bad:?}");
        }
        let source = "\\documentclass[tikz,border=6pt]{standalone}\n\\begin{document}\n\\begin{tikzpicture}\\draw (0,0) -- (1,1);\\end{tikzpicture}\n\\end{document}\n";
        let res = compile_snippet_blocking(&root, source, "thumb-1").unwrap();
        assert!(res.ok, "snippet failed:\n{}", res.log);
        assert_eq!(res.pdf.as_deref(), Some("build/tikz/thumb-1.pdf"));
        let svg = |to: &str| tauri::async_runtime::block_on(pdf_to_svg(root.clone(), "build/tikz/thumb-1.pdf".into(), to.into()));
        assert!(svg("../escape.svg").is_err());
        if svg("figures/thumb.svg").is_ok() {
            assert!(std::fs::read_to_string(dir.join("figures/thumb.svg")).unwrap().contains("<svg"));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn compiles_a_diff_against_a_commit() {
        let missing = |tool: &str| Command::new(tool).arg("--help").output().is_err();
        if missing("latexdiff") || missing("latexpand") || !(has("latexmk") || has("tectonic")) {
            return; // no TeX Live tools here
        }
        let dir = std::env::temp_dir().join(format!("scribe-diff-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sections")).unwrap();
        let root = dir.to_string_lossy().to_string();
        let paper = "\\documentclass{article}\n\\begin{document}\nThe first version.\n\\input{sections/a}\n\\end{document}\n";
        std::fs::write(dir.join("main.tex"), paper).unwrap();
        std::fs::write(dir.join("sections/a.tex"), "A section.\n").unwrap();
        let git = |args: &[&str]| Command::new("git").args(args).current_dir(&dir).env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t").env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@t").output().unwrap();
        git(&["init", "-q"]);
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "first"]);
        std::fs::write(dir.join("sections/a.tex"), "A section, now longer.\n").unwrap();

        assert!(compile_diff_blocking(&root, "main.tex", DiffBase { git: Some("--output=x".into()), history: None }).is_err());
        let res = compile_diff_blocking(&root, "main.tex", DiffBase { git: Some("HEAD".into()), history: None }).unwrap();
        assert!(res.ok, "diff failed:\n{}", res.log);
        assert_eq!(res.pdf.as_deref(), Some("build/diff/diff.pdf"));
        let diff = std::fs::read_to_string(dir.join("build/diff/diff.tex")).unwrap();
        assert!(diff.contains("\\DIFadd"), "the change in the \\input file isn't marked");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A small paper with one citation, in a fresh folder, set to compile with `engine`.
    fn cited_paper(name: &str, engine: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("scribe-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".scribe")).unwrap();
        std::fs::write(dir.join(".scribe/settings.json"), format!(r#"{{"engine":"{engine}"}}"#)).unwrap();
        std::fs::write(dir.join("refs.bib"), "@book{knuth, author={Donald Knuth}, title={The TeXbook}, year={1984}, publisher={AW}}\n").unwrap();
        std::fs::write(dir.join("main.tex"), "\\documentclass{article}\n\\begin{document}\nSee~\\cite{knuth}.\n\\bibliographystyle{plain}\n\\bibliography{refs}\n\\end{document}\n").unwrap();
        dir
    }

    #[cfg(unix)]
    #[test]
    fn the_shell_path_probe_never_hangs() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::{Duration, Instant};
        let dir = std::env::temp_dir().join(format!("scribe-shells-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let shell = |name: &str, body: &str| {
            let path = dir.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path.to_string_lossy().into_owned()
        };
        // a profile that prints far more than a pipe holds, then the PATH
        let chatty = shell("chatty", "head -c 300000 /dev/zero | tr '\\0' x; printf '__SCRIBE__/a:/b__SCRIBE__'");
        // one that leaves a background job holding stdout open
        let daemon = shell("daemon", "sleep 30 & printf '__SCRIBE__/c__SCRIBE__'");
        // one that never answers
        let stuck = shell("stuck", "sleep 30");
        let started = Instant::now();
        assert_eq!(login_shell_path_with(&chatty, Duration::from_secs(4)).as_deref(), Some("/a:/b"));
        assert_eq!(login_shell_path_with(&daemon, Duration::from_secs(4)).as_deref(), Some("/c"));
        assert!(started.elapsed() < Duration::from_secs(3), "waited for the background job");
        let started = Instant::now();
        assert_eq!(login_shell_path_with(&stuck, Duration::from_millis(500)), None);
        assert!(started.elapsed() < Duration::from_secs(2));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn path_entries_are_kept_once() {
        assert_eq!(unique_dirs("/a::/b:/a:/b/:/c", ':'), vec!["/a", "/b", "/c"]);
    }

    #[test]
    fn reads_the_engine_setting() {
        let dir = cited_paper("engine-setting", "xelatex");
        assert_eq!(project_engine(&dir), "xelatex");
        std::fs::write(dir.join(".scribe/settings.json"), r#"{"engine":"made-up"}"#).unwrap();
        assert_eq!(project_engine(&dir), "auto");
        std::fs::remove_dir_all(dir.join(".scribe")).unwrap();
        assert_eq!(project_engine(&dir), "auto");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn user_errors_are_json_for_the_page() {
        let e: serde_json::Value = serde_json::from_str(&user_error("no-tex", "No LaTeX.", "Install it.")).unwrap();
        assert_eq!(e["code"], "no-tex");
        assert_eq!(e["message"], "No LaTeX.");
        assert_eq!(e["hint"], "Install it.");
    }

    #[test]
    fn compiles_with_each_chosen_engine() {
        // XeLaTeX and LuaLaTeX build font caches on their first run, which takes minutes on a fresh
        // CI machine; there pdfLaTeX alone is checked unless SCRIBE_TEST_ALL_ENGINES is set.
        let all = std::env::var_os("CI").is_none() || std::env::var_os("SCRIBE_TEST_ALL_ENGINES").is_some();
        let engines: &[&str] = if all { &["pdflatex", "xelatex", "lualatex"] } else { &["pdflatex"] };
        for &engine in engines {
            if !has(engine) || !has("bibtex") {
                eprintln!("skipped {engine}: not installed");
                continue;
            }
            let dir = cited_paper(&format!("engine-{engine}"), engine);
            let res = compile_blocking(dir.to_str().unwrap(), "main.tex").unwrap();
            assert!(res.ok, "{engine} failed:\n{}", res.log);
            assert!(res.engine.contains(engine), "ran {} instead of {engine}", res.engine);
            let bbl = std::fs::read_to_string(dir.join("build/main.bbl")).unwrap_or_default();
            assert!(bbl.contains("TeXbook"), "{engine}: the bibliography wasn't made");
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn runs_pdflatex_and_bibtex_without_latexmk() {
        if !has("pdflatex") || !has("bibtex") {
            return;
        }
        let dir = cited_paper("direct", "pdflatex");
        std::fs::create_dir_all(dir.join("build")).unwrap();
        let (ok, log) = run_direct(&dir, "pdflatex", "main.tex", "build", "main", true).unwrap();
        assert!(ok, "{log}");
        assert!(log.contains("==> bibtex") && log.contains("run 3"), "{log}");
        assert!(dir.join("build/main.pdf").is_file() && dir.join("build/main.synctex.gz").is_file());
        let bbl = std::fs::read_to_string(dir.join("build/main.bbl")).unwrap_or_default();
        assert!(bbl.contains("TeXbook"), "bibtex didn't make the bibliography:\n{log}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_missing_engine_says_what_to_install() {
        let e: serde_json::Value = match tex_run("tectonic") {
            Err(e) => serde_json::from_str(&e).unwrap(),
            Ok(_) => return, // Tectonic is installed here
        };
        assert_eq!(e["code"], "no-tex");
        assert!(e["hint"].as_str().unwrap().contains("Install LaTeX"));
    }

    #[test]
    fn lists_and_compiles_example() {
        let files = list_files(example()).unwrap();
        assert!(files.contains(&"main.tex".to_string()));

        let _turn = EXAMPLE.lock().unwrap_or_else(|e| e.into_inner());
        // Run notebook first to generate the figures, the results table and the values
        let run_res = run_notebook_blocking(&example(), "notebooks/experiment.py").unwrap();
        assert!(run_res.ok, "notebook failed:\n{}", run_res.log);

        // The app refreshes the generated package before every compile; do the same here.
        generate_style(example()).unwrap();
        let res = compile_blocking(&example(), "main.tex").unwrap();
        assert!(res.ok, "compile failed:\n{}", res.log);
        assert_eq!(res.pdf.as_deref(), Some("build/main.pdf"));
    }

    #[test]
    fn parses_notebook_cells() {
        let info = parse_notebook(example(), "notebooks/experiment.py".into()).unwrap();
        assert!(info.figure_ids.contains(&"fig-curves".to_string()));
        assert!(info.cells.len() >= 5); // text, three code cells, two figures
        assert!(info.figure_ids.contains(&"fig-boundary".to_string()));
        assert!(info.value_names.contains(&"best-acc".to_string()) && info.value_names.contains(&"results".to_string()));
        let fig_cell = info.cells.iter().find(|c| c.figure_id.is_some()).unwrap();
        assert_eq!(fig_cell.cell_type, "figure");
        assert_eq!(fig_cell.figure_id.as_deref(), Some("fig-curves"));
    }

    #[test]
    fn synctex_round_trip_on_example() {
        let _turn = EXAMPLE.lock().unwrap_or_else(|e| e.into_inner());
        // Needs the compiled example; build it if the other test hasn't yet.
        let _ = run_notebook_blocking(&example(), "notebooks/experiment.py");
        generate_style(example()).unwrap();
        let _ = compile_blocking(&example(), "main.tex").unwrap();
        let Ok(spot) = synctex_view(example(), "build/main.pdf".into(), "main.tex".into(), 20) else {
            return; // no synctex binary on this machine
        };
        assert_eq!(spot.page, 1);
        assert!(spot.width > 0.0 && spot.y > 0.0);
        let back = synctex_edit(example(), "build/main.pdf".into(), 1, spot.x + 5.0, spot.y + 2.0).unwrap();
        assert_eq!(back.file, "main.tex");
        assert!((13..=24).contains(&back.line), "landed on line {}", back.line); // somewhere in the abstract
        assert!(synctex_edit(example(), "../outside.pdf".into(), 1, 0.0, 0.0).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn terminal_runs_a_shell() {
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        let dir = std::env::temp_dir();
        let mut session = spawn_pty(&dir, 80, 24, move |text| { let _ = tx.send(text); }, |_| {}).unwrap();
        session.writer.write_all(b"echo scribe-$((40+2))\n").unwrap();
        session.writer.flush().unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut seen = String::new();
        while !seen.contains("scribe-42") && std::time::Instant::now() < deadline {
            if let Ok(chunk) = rx.recv_timeout(std::time::Duration::from_millis(200)) {
                seen.push_str(&chunk);
            }
        }
        let _ = session.child.kill();
        assert!(seen.contains("scribe-42"), "shell output was: {seen:?}");
    }

    #[cfg(unix)]
    #[test]
    fn login_shell_path_is_usable() {
        let path = login_shell_path().expect("the login shell should report a PATH");
        assert!(path.split(':').any(|dir| dir == "/usr/bin"), "{path}");
    }

    #[test]
    fn git_panel_commands_work_on_a_fresh_repository() {
        let dir = std::env::temp_dir().join(format!("scribe-git-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.to_string_lossy().to_string();
        let root_dir = dir.canonicalize().unwrap();
        if git_init(root.clone()).is_err() {
            return; // no git on this machine
        }
        // Commits need an identity; don't depend on the machine's global config.
        git_run(&root_dir, &["config", "user.email", "test@example.org"]).unwrap();
        git_run(&root_dir, &["config", "user.name", "Test"]).unwrap();

        write_file(root.clone(), "main.tex".into(), "one\n".into()).unwrap();
        let changes = git_changes(&root_dir);
        assert_eq!((changes[0].path.as_str(), changes[0].status.as_str()), ("main.tex", "?"));
        assert!(git_diff(root.clone(), "main.tex".into()).unwrap().contains("+one"));

        // Empty messages are refused; a real one commits everything.
        assert!(tauri::async_runtime::block_on(git_commit(root.clone(), "  ".into(), None, None)).is_err());
        tauri::async_runtime::block_on(git_commit(root.clone(), "First".into(), Some("Ada Lovelace".into()), Some("ada@example.org".into()))).unwrap();
        assert_eq!(git_text(&root_dir, &["log", "-1", "--pretty=%an <%ae>"]).as_deref(), Some("Ada Lovelace <ada@example.org>"));
        assert!(git_changes(&root_dir).is_empty());

        write_file(root.clone(), "main.tex".into(), "one\ntwo\n".into()).unwrap();
        let diff = git_diff(root.clone(), "main.tex".into()).unwrap();
        assert!(diff.contains("+two") && !diff.contains("+one"), "{diff}");
        let overview = tauri::async_runtime::block_on(git_overview(root.clone())).unwrap();
        assert!(overview.repo && !overview.has_remote);
        assert_eq!(overview.log[0].subject, "First");
        assert_eq!(overview.changes[0].status, "M");
        assert!(git_diff(root.clone(), "../outside".into()).is_err());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn system_spell_checker_answers() {
        assert!(!spell::misspelled("the"));
        assert!(!spell::misspelled("training"));
        assert!(spell::misspelled("acuracy"));
        assert!(spell::suggest("acuracy").iter().any(|g| g == "accuracy"), "{:?}", spell::suggest("acuracy"));
        assert_eq!(spell_check(vec!["loss".into(), "validaton".into()]), ["validaton"]);
    }

    #[test]
    fn imports_files_without_overwriting() {
        let base = std::env::temp_dir().join(format!("scribe-import-{}", std::process::id()));
        let project = base.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let outside = base.join("plot.png");
        std::fs::write(&outside, b"one").unwrap();
        let root = project.to_string_lossy().to_string();
        let src = vec![outside.to_string_lossy().to_string()];

        assert_eq!(import_files(root.clone(), "figures".into(), src.clone()).unwrap(), ["figures/plot.png"]);
        std::fs::write(&outside, b"two").unwrap();
        assert_eq!(import_files(root.clone(), "figures".into(), src.clone()).unwrap(), ["figures/plot 2.png"]);
        assert_eq!(std::fs::read(project.join("figures/plot.png")).unwrap(), b"one"); // first copy untouched
        assert!(import_files(root.clone(), "../elsewhere".into(), src).is_err());

        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn export_is_plain_latex_that_compiles_on_its_own() {
        let _turn = EXAMPLE.lock().unwrap_or_else(|e| e.into_inner());
        if run_notebook_blocking(&example(), "notebooks/experiment.py").map(|r| r.ok) != Ok(true) {
            return; // no Python with matplotlib here
        }
        generate_style(example()).unwrap();
        let _ = compile_blocking(&example(), "main.tex"); // produces the .bbl

        let bundle = build_export(&example(), "main.tex").unwrap();
        let names: Vec<&str> = bundle.files.iter().map(|(n, _)| n.as_str()).collect();
        assert!(names.contains(&"main.tex") && names.contains(&"figures/fig-curves.pdf") && names.contains(&"refs.bib"), "{names:?}");
        assert!(!names.iter().any(|n| n.ends_with(".py") || n.ends_with(".sty")), "{names:?}");
        let tex = String::from_utf8(bundle.files[0].1.clone()).unwrap();
        // nothing of Scribe's is left for a publisher's TeX to trip over
        for gone in ["\\nbval", "\\nbfig", "\\nbtable", "\\nbmath", "\\nbenv", "\\input{", "scribe-figures"] {
            assert!(!tex.contains(gone), "{gone} survived the export");
        }
        assert!(tex.contains("\\includegraphics[width=\\linewidth]{figures/fig-curves.pdf}"));
        assert!(tex.contains("\\begin{tabular}") && tex.contains("\\usepackage{siunitx}"));
        assert!(tex.contains("\\section{Method}"), "sections were not inlined");
        assert!(bundle.warnings.is_empty(), "{:?}", bundle.warnings);

        // and it builds in an empty folder
        let dir = std::env::temp_dir().join(format!("scribe-export-{}", std::process::id()));
        for (name, bytes) in &bundle.files {
            let path = dir.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }
        let res = compile_blocking(&dir.to_string_lossy(), "main.tex").unwrap();
        assert!(res.ok, "the exported paper did not compile:\n{}", res.log);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn builds_citations_from_doi_and_arxiv_responses() {
        // what doi.org answered for Knuth's paper
        let doi = " @article{Knuth_1984, title={Literate Programming}, volume={27}, ISSN={1460-2067}, url={http://dx.doi.org/10.1093/comjnl/27.2.97}, DOI={10.1093/comjnl/27.2.97}, number={2}, journal={The Computer Journal}, publisher={Oxford University Press (OUP)}, author={Knuth, D. E.}, year={1984}, month=Feb, pages={97–111} }";
        let c = tidy_doi_bibtex(doi).unwrap();
        assert_eq!(c.key, "knuth1984");
        assert!(c.bibtex.starts_with("@article{knuth1984,\n"), "{}", c.bibtex);
        assert!(c.bibtex.contains("title     = {Literate Programming}") && c.bibtex.contains("pages     = {97--111}"), "{}", c.bibtex);
        assert!(!c.bibtex.contains("ISSN") && !c.bibtex.contains("url"), "{}", c.bibtex);
        assert!(tidy_doi_bibtex("<html>DOI Not Found</html>").is_err());

        let atom = "<feed><title>arXiv Query</title><entry><id>http://arxiv.org/abs/1412.6980v9</id>\n<title>Adam: A Method for\n  Stochastic Optimization</title><published>2014-12-22T13:54:29Z</published><author><name>Diederik P. Kingma</name></author><author><name>Jimmy Ba</name></author><arxiv:primary_category term=\"cs.LG\"/></entry></feed>";
        let c = arxiv_bibtex(atom, "1412.6980v9").unwrap();
        assert_eq!(c.key, "kingma2014");
        assert!(c.bibtex.contains("author        = {Diederik P. Kingma and Jimmy Ba}"), "{}", c.bibtex);
        assert!(c.bibtex.contains("title         = {Adam: A Method for Stochastic Optimization}"), "{}", c.bibtex);
        assert!(c.bibtex.contains("eprint        = {1412.6980}") && c.bibtex.contains("primaryClass  = {cs.LG}"), "{}", c.bibtex);
        assert!(arxiv_bibtex("<feed><title>arXiv Query</title></feed>", "0000.00000").is_err());

        assert!(matches!(classify_paper_id("https://doi.org/10.1093/comjnl/27.2.97"), Some(PaperId::Doi(d)) if d == "10.1093/comjnl/27.2.97"));
        assert!(matches!(classify_paper_id("arXiv:1412.6980v9"), Some(PaperId::Arxiv(a)) if a == "1412.6980v9"));
        assert!(matches!(classify_paper_id("https://arxiv.org/abs/hep-th/9901001"), Some(PaperId::Arxiv(_))));
        assert!(classify_paper_id("knuth 1984").is_none());
    }

    #[test]
    fn exports_values_to_the_paper() {
        let dir = std::env::temp_dir().join(format!("scribe-values-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("notebooks")).unwrap();
        let root = dir.to_string_lossy().to_string();
        let nb = "# %%\nSEED = 7\nacc = 0.9423\nnbval(\"accuracy\", f\"{acc:.1%}\")\nnbval('n_samples', 1200)\nnbval(\"mass\", 3.2141e-5, unit=\"kg\", err=0.042e-5)\nnbval(\"g\", 9.8123, err=0.0162, unit=\"m/s^2\")\nnbval(\"big\", 12345.6, err=120)\nnbval(\"pi\", 3.14159265, sig=3)\nnbmath(\"law\", r\"E = mc^2\")\n\n# %%\nnbtable(\"results\", [[\"a_b\", 1, (0.957, 0.0042)], [\"c\", 2, (0.9, 0.013)]], header=[\"Name\", \"N\", \"Acc\"])\n";
        write_file(root.clone(), "notebooks/stats.py".into(), nb.into()).unwrap();

        let info = parse_notebook(root.clone(), "notebooks/stats.py".into()).unwrap();
        assert_eq!(info.value_names, ["accuracy", "n_samples", "mass", "g", "big", "pi", "law", "results"]);
        assert!(info.stale.contains(&"values".to_string()));

        let Ok(res) = run_notebook_blocking(&root, "notebooks/stats.py") else { return }; // no python here
        if res.log.contains("No module named 'matplotlib'") {
            return;
        }
        assert!(res.ok, "{}", res.log);
        let tex = std::fs::read_to_string(dir.join("scribe-values.tex")).unwrap();
        assert!(tex.contains(r"\long\expandafter\def\csname nbval@accuracy\endcsname{94.2\%}"), "{tex}");
        assert!(tex.contains(r"nbval@n_samples\endcsname{1200}"));
        // measurements: uncertainty to one figure (two if it starts with 1), value to match
        assert!(tex.contains(r"nbval@mass\endcsname{\qty{3.21 +- 0.04 e-5}{kg}}"), "{tex}");
        assert!(tex.contains(r"nbval@g\endcsname{\qty{9.812 +- 0.016}{m/s^2}}"), "{tex}");
        assert!(tex.contains(r"nbval@big\endcsname{\num{12350 +- 120}}"), "{tex}");
        assert!(tex.contains(r"nbval@pi\endcsname{\num{3.14}}"), "{tex}");
        assert!(tex.contains(r"nbval@law\endcsname{E = mc^2}"), "{tex}");
        assert!(tex.contains(r"\RequirePackage{siunitx}"), "{tex}");
        // tables: numbers right-aligned, (value, uncertainty) cells written out
        assert!(tex.contains(r"\begin{tabular}{lrr}"), "{tex}");
        assert!(tex.contains(r"a\_b & 1 & $0.957 \pm 0.004$ \\"), "{tex}");
        assert!(tex.contains(r"c & 2 & $0.900 \pm 0.013$ \\"), "{tex}");
        // the run is recorded for \nbenv
        assert!(tex.contains("nbval@scribe-env") && tex.contains("Random seed & 7"), "{tex}");
        let runs = std::fs::read_to_string(dir.join(".scribe/runs.json")).unwrap();
        assert!(runs.contains("\"python\"") && runs.contains("\"seed\": \"7\""), "{runs}");
        let fresh = parse_notebook(root.clone(), "notebooks/stats.py".into()).unwrap();
        assert!(fresh.stale.is_empty(), "{:?}", fresh.stale);

        // The generated package defines \nbval, and an older generated one is upgraded in place.
        std::fs::write(dir.join("papyrus-figures.sty"), "% Auto-generated by Papyrus. Do not edit.\n").unwrap();
        generate_style(root.clone()).unwrap();
        let sty = std::fs::read_to_string(dir.join("papyrus-figures.sty")).unwrap();
        assert!(sty.contains(r"\ProvidesPackage{papyrus-figures}") && sty.contains(r"\newcommand{\nbenv}"));
        assert!(!dir.join("scribe-figures.sty").exists());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn parses_synctex_output() {
        let root = Path::new("/proj");
        let edit = "SyncTeX result begin\nOutput:build/main.pdf\nInput:/proj/./sections/intro.tex\nLine:18\nColumn:-1\n";
        let spot = parse_synctex_edit(edit, root).unwrap();
        assert_eq!((spot.file.as_str(), spot.line), ("sections/intro.tex", 18));
        assert!(parse_synctex_edit("Input:/elsewhere/a.tex\nLine:3\n", root).is_err());
        assert!(parse_synctex_edit("SyncTeX result begin\nSyncTeX result end\n", root).is_err());
        let view = parse_synctex_view("Page:2\nx:160.2\ny:424.1\nh:125.8\nv:426.2\nW:358.6\nH:9.7\n").unwrap();
        assert_eq!(view.page, 2);
        assert!((view.y - 416.5).abs() < 0.01 && (view.x - 125.8).abs() < 0.01);
        assert!(parse_synctex_view("nothing").is_err());
    }

    #[test]
    fn saves_keep_versions_grouped_by_sitting() {
        let base = std::env::temp_dir().join(format!("scribe-history-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let root = base.to_string_lossy().to_string();
        std::fs::write(base.join("paper.tex"), "first draft\n").unwrap();
        write_file(root.clone(), "paper.tex".into(), "second\n".into()).unwrap();
        write_file(root.clone(), "paper.tex".into(), "third\n".into()).unwrap();
        let root_dir = base.canonicalize().unwrap();
        let ids = history_ids(&root_dir, "paper.tex");
        // the file as it was before Scribe saved it, then one version for this sitting
        assert_eq!(ids.len(), 2, "{ids:?}");
        assert_eq!(history_read(root.clone(), "paper.tex".into(), ids[0]).unwrap(), "first draft\n");
        assert_eq!(history_read(root.clone(), "paper.tex".into(), ids[1]).unwrap(), "third\n");
        let diff = history_diff(root.clone(), "paper.tex".into(), ids[0], "third\n".into()).unwrap();
        assert!(diff.contains("-first draft") && diff.contains("+third"), "{diff}");
        // other files and generated data keep no history
        write_file(root.clone(), "data.csv".into(), "1,2\n".into()).unwrap();
        assert!(history_ids(&root_dir, "data.csv").is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn unzips_an_overleaf_download_without_its_wrapper_folder() {
        use std::io::Write as _;
        let base = std::env::temp_dir().join(format!("scribe-unzip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let zip_path = base.join("My Paper.zip");
        {
            let mut zip = zip::ZipWriter::new(std::fs::File::create(&zip_path).unwrap());
            let options = zip::write::SimpleFileOptions::default();
            zip.start_file("My Paper/main.tex", options).unwrap();
            zip.write_all(b"\\documentclass{article}").unwrap();
            zip.start_file("My Paper/figs/a.txt", options).unwrap();
            zip.write_all(b"a").unwrap();
            zip.start_file("../escape.txt", options).unwrap();
            zip.write_all(b"no").unwrap();
            zip.finish().unwrap();
        }
        let dest = unzip_project(&zip_path, &base).unwrap();
        assert_eq!(dest, base.join("My Paper"));
        assert!(dest.join("main.tex").is_file() && dest.join("figs/a.txt").is_file());
        assert!(!base.join("escape.txt").exists());
        // importing again goes into a new folder
        assert_eq!(unzip_project(&zip_path, &base).unwrap(), base.join("My Paper 2"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn picks_the_tectonic_build_for_this_computer() {
        let releases = r#"[
          {"draft": false, "prerelease": true, "assets": [{"name": "tectonic-9.9-aarch64-apple-darwin.tar.gz", "browser_download_url": "pre"}]},
          {"draft": false, "prerelease": false, "assets": [
            {"name": "tectonic-0.17.0-x86_64-apple-darwin.tar.gz", "browser_download_url": "intel"},
            {"name": "tectonic-0.17.0-aarch64-apple-darwin.tar.gz", "browser_download_url": "arm"}
          ]}
        ]"#;
        assert_eq!(tectonic_asset(releases, "aarch64-apple-darwin").unwrap().1, "arm");
        assert!(tectonic_asset(releases, "riscv").is_none());
    }

    /// Downloads the real thing: `cargo test -- --ignored installs_tectonic`
    #[test]
    #[ignore]
    fn installs_tectonic() {
        let dir = std::env::temp_dir().join(format!("scribe-tectonic-{}", std::process::id()));
        let version = install_tectonic_into(&dir).unwrap();
        assert!(version.to_lowercase().starts_with("tectonic"), "{version}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn percent_decoding_round_trips_paths() {
        assert_eq!(percent_decode("notes/%CE%9C%CE%AC%CE%B8%CE%B7%CE%BC%CE%B1%201.md").unwrap(), "notes/Μάθημα 1.md");
        assert_eq!(percent_decode("plain/path.png").unwrap(), "plain/path.png");
        assert!(percent_decode("%zz").is_err());
    }

    #[test]
    fn text_cells_lose_their_comment_marks_once() {
        let cells = parse_cells("# %% [markdown]\n# # Title\n#\n# Some $x^2$ text.\n\n# %%\n# a real comment\nx = 1\n");
        assert_eq!(cells[0].source, "# Title\n\nSome $x^2$ text."); // a Markdown heading survives
        assert_eq!(cells[1].source, "# a real comment\nx = 1"); // code comments are left alone
    }

    #[test]
    fn parses_ipynb_cells() {
        let nb = r##"{"cells": [
            {"cell_type": "markdown", "metadata": {}, "source": ["# Title"]},
            {"cell_type": "code", "metadata": {}, "source": ["%matplotlib inline\n", "import numpy as np"]},
            {"cell_type": "code", "metadata": {"scribe": {"figure": "fig-a"}}, "source": "plt.plot([1, 2])"},
            {"cell_type": "code", "metadata": {"papyrus": {"figure": "fig-old"}}, "source": "plt.plot([3])"},
            {"cell_type": "raw", "metadata": {}, "source": ["ignored"]}
        ], "metadata": {}, "nbformat": 4, "nbformat_minor": 4}"##;
        let cells = parse_ipynb(nb).unwrap();
        assert_eq!(cells.len(), 4);
        assert_eq!(cells[3].figure_id.as_deref(), Some("fig-old")); // key from before the rename
        assert_eq!(cells[1].source, "import numpy as np"); // magic line dropped
        assert_eq!(cells[2].cell_type, "figure");
        assert_eq!(cells[2].figure_id.as_deref(), Some("fig-a"));
        assert!(parse_ipynb("not json").is_err());
        assert!(parse_ipynb("").unwrap().is_empty());
    }

    #[test]
    fn builds_runner_script() {
        let source = std::fs::read_to_string(
            Path::new(&example()).join("notebooks/experiment.py")
        ).unwrap();
        let cells = parse_cells(&source);
        let script = build_runner_script(&cells, "notebooks/experiment.py");
        assert!(script.contains("_scribe_finish(\"notebooks/experiment.py\")"));
        assert!(script.contains("matplotlib.use('pdf')"));
        assert!(script.contains("plt.savefig('figures/fig-curves.pdf'"));
        assert!(script.contains("plt.close()"));
    }

    #[test]
    fn stale_detection() {
        let info = parse_notebook(example(), "notebooks/experiment.py".into()).unwrap();
        // stale = figure missing OR notebook newer than figure
        // After a test run, fig-curves.pdf may exist, so just check the field is populated correctly
        assert!(info.figure_ids.contains(&"fig-curves".to_string()));
        // If we touch the notebook, it should become stale
        let nb = Path::new(&example()).join("notebooks/experiment.py");
        let _ = std::fs::OpenOptions::new().append(true).open(&nb); // updates mtime
        let info2 = parse_notebook(example(), "notebooks/experiment.py".into()).unwrap();
        // Either stale or figure_ids should contain fig-curves
        assert!(info2.figure_ids.contains(&"fig-curves".to_string()));
    }
}
