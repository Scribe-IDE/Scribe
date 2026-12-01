//! `scribe --mcp --project <dir> [--allow-writes]`: a Model Context Protocol server over stdio, so
//! Claude (Desktop or Code) can work on one Scribe project: read it, compile it, run its
//! notebooks and, when allowed, edit its files. The project is fixed at launch; every path goes
//! through `resolve()`, like every file command of the app, so nothing outside it can be touched.
//! Writes go through `write_file`: atomic, and a version of the old text is kept in
//! .scribe/history, so any change can be undone from the History panel.

use crate::{compile_blocking, generate_style, list_files, read_file, resolve, run_notebook_blocking, search_project, write_file};
use rmcp::{
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig},
    schemars, tool, tool_handler, tool_router, ErrorData, ServerHandler, ServiceExt,
};
use serde::Deserialize;
use std::path::{Path, PathBuf};

/// Longest text a tool returns; the end of a long log is what matters, the start of a long file.
const MAX_OUTPUT: usize = 60_000;

#[derive(Clone)]
pub struct Scribe {
    root: String,
    tool_router: ToolRouter<Self>,
}

fn ok(text: impl Into<String>) -> Result<CallToolResult, ErrorData> {
    Ok(CallToolResult::success(vec![ContentBlock::text(text.into())]))
}

/// A failure the model should read and act on (a missing file, a refused edit), not a protocol error.
fn refused(text: impl Into<String>) -> Result<CallToolResult, ErrorData> {
    Ok(CallToolResult::error(vec![ContentBlock::text(text.into())]))
}

fn head(text: &str) -> String {
    if text.len() <= MAX_OUTPUT {
        return text.to_string();
    }
    let cut = (0..=MAX_OUTPUT).rev().find(|&i| text.is_char_boundary(i)).unwrap_or(0);
    format!("{}\n… ({} more bytes; read a line range to see the rest)", &text[..cut], text.len() - cut)
}

fn tail(text: &str) -> String {
    if text.len() <= MAX_OUTPUT {
        return text.to_string();
    }
    let start = (text.len() - MAX_OUTPUT..text.len()).find(|&i| text.is_char_boundary(i)).unwrap_or(0);
    format!("… ({start} earlier bytes left out)\n{}", &text[start..])
}

/// Errors from the app's commands may be `user_error` JSON; give the model the words.
fn words(e: String) -> String {
    match serde_json::from_str::<serde_json::Value>(&e) {
        Ok(v) if v.get("message").is_some() => {
            let message = v["message"].as_str().unwrap_or_default();
            match v["hint"].as_str() {
                Some(hint) if !hint.is_empty() => format!("{message} {hint}"),
                _ => message.to_string(),
            }
        }
        _ => e,
    }
}

/// The paper: main.tex, else the .tex file with \documentclass (as the app picks it).
fn main_file(root: &str) -> Option<String> {
    let files = list_files(root.to_string()).ok()?;
    if files.iter().any(|f| f == "main.tex") {
        return Some("main.tex".into());
    }
    files.into_iter().filter(|f| f.ends_with(".tex")).find(|f| {
        resolve(root, f).ok().and_then(|p| std::fs::read_to_string(p).ok()).is_some_and(|t| t.contains("\\documentclass"))
    })
}

/// `file:line: message` problems from a LaTeX log (latexmk -file-line-error, Tectonic, pdflatex).
fn log_problems(log: &str) -> Vec<String> {
    let mut found = Vec::new();
    for line in log.lines() {
        let line = line.trim_start_matches("error: ").trim_start_matches("warning: ").trim_start_matches("./");
        let Some((file, rest)) = line.split_once(':') else { continue };
        if !file.ends_with(".tex") && !file.ends_with(".sty") && !file.ends_with(".bib") && !file.ends_with(".cls") && !file.ends_with(".tikz") {
            continue;
        }
        let Some((number, message)) = rest.split_once(':') else { continue };
        let message = message.trim();
        // latexmk's summaries point at nothing to fix ("==> Fatal error occurred, …")
        if message.starts_with("==>") || message.starts_with("Emergency stop") {
            continue;
        }
        if number.parse::<usize>().is_ok() && !found.iter().any(|f: &String| f.ends_with(message)) {
            found.push(format!("{file}:{number}: {message}"));
        }
    }
    for line in log.lines().filter(|l| l.starts_with("! ")) {
        if found.is_empty() {
            found.push(line.trim_start_matches("! ").to_string());
        }
    }
    found
}

/// Headings, figures, tables and \input lines of a .tex file, with their line numbers.
fn outline_of(text: &str) -> Vec<String> {
    const MARKS: [&str; 9] = ["\\part", "\\chapter", "\\section", "\\subsection", "\\subsubsection", "\\paragraph", "\\begin{figure", "\\begin{table", "\\input"];
    let mut out = Vec::new();
    for (i, raw) in text.lines().enumerate() {
        let line = raw.split('%').next().unwrap_or_default().trim();
        if MARKS.iter().any(|m| line.starts_with(m)) || line.starts_with("\\include{") {
            out.push(format!("{:>5}  {}", i + 1, line));
        }
    }
    out
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct PathArg {
    /// Path of a file in the project, relative to the project folder, e.g. "main.tex" or "notebooks/fit.py".
    path: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct ReadArgs {
    /// Path relative to the project folder.
    path: String,
    /// First line to return (1-based). Omit to start at the top.
    from_line: Option<usize>,
    /// Last line to return (inclusive). Omit to read to the end.
    to_line: Option<usize>,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct SearchArgs {
    /// Text to look for in the project's text files.
    query: String,
    /// Match upper and lower case exactly. Default false.
    case_sensitive: Option<bool>,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct WriteArgs {
    /// Path relative to the project folder. Missing folders are not created; the file is.
    path: String,
    /// The whole new content of the file.
    content: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct EditArgs {
    /// Path relative to the project folder.
    path: String,
    /// Exact text to replace. It must appear exactly once in the file; include enough context to make it unique.
    old_text: String,
    /// The text that takes its place.
    new_text: String,
}

#[tool_router]
impl Scribe {
    pub fn new(root: String, allow_writes: bool) -> Self {
        let mut tool_router = Self::tool_router();
        if !allow_writes {
            // not offered at all, rather than offered and refused
            tool_router.remove_route("write_file");
            tool_router.remove_route("edit_file");
        }
        Self { root, tool_router }
    }

    #[tool(description = "List the project's files (paths relative to the project folder). Build output and hidden folders are left out.", annotations(read_only_hint = true))]
    async fn list_files(&self) -> Result<CallToolResult, ErrorData> {
        match list_files(self.root.clone()) {
            Ok(files) => ok(files.join("\n")),
            Err(e) => refused(words(e)),
        }
    }

    #[tool(description = "Read a text file of the project, optionally only a range of lines. Lines are numbered in the output.", annotations(read_only_hint = true))]
    async fn read_file(&self, Parameters(args): Parameters<ReadArgs>) -> Result<CallToolResult, ErrorData> {
        let text = match read_file(self.root.clone(), args.path.clone()) {
            Ok(text) => text,
            Err(e) => return refused(format!("Can't read {}: {}", args.path, words(e))),
        };
        let from = args.from_line.unwrap_or(1).max(1);
        let to = args.to_line.unwrap_or(usize::MAX);
        let numbered: String = text
            .lines()
            .enumerate()
            .filter(|(i, _)| *i + 1 >= from && *i < to)
            .map(|(i, line)| format!("{:>5}\t{line}\n", i + 1))
            .collect();
        ok(head(&numbered))
    }

    #[tool(description = "The structure of the paper: its main .tex file, then the sections, figures, tables and \\input lines of each .tex file with line numbers.", annotations(read_only_hint = true))]
    async fn outline(&self) -> Result<CallToolResult, ErrorData> {
        let files = list_files(self.root.clone()).unwrap_or_default();
        let mut out = format!("Main file: {}\n", main_file(&self.root).unwrap_or_else(|| "(none: no .tex file with \\documentclass)".into()));
        for file in files.iter().filter(|f| f.ends_with(".tex")) {
            let Ok(text) = read_file(self.root.clone(), file.clone()) else { continue };
            let lines = outline_of(&text);
            if !lines.is_empty() {
                out.push_str(&format!("\n{file}\n{}\n", lines.join("\n")));
            }
        }
        ok(head(&out))
    }

    #[tool(description = "Search the project's text files for a string. Returns file:line: text for each match.", annotations(read_only_hint = true))]
    async fn search(&self, Parameters(args): Parameters<SearchArgs>) -> Result<CallToolResult, ErrorData> {
        match search_project(self.root.clone(), args.query, args.case_sensitive.unwrap_or(false)) {
            Ok(found) if found.is_empty() => ok("No matches."),
            Ok(found) => ok(head(&found.iter().map(|m| format!("{}:{}: {}", m.file, m.line, m.text.trim())).collect::<Vec<_>>().join("\n"))),
            Err(e) => refused(words(e)),
        }
    }

    #[tool(description = "Values and tables the notebooks exported for the paper (nbval, nbtable), as JSON keyed by notebook. They are what \\nbval{name} prints.", annotations(read_only_hint = true))]
    async fn notebook_values(&self) -> Result<CallToolResult, ErrorData> {
        match resolve(&self.root, crate::VALUES_JSON).ok().and_then(|p| std::fs::read_to_string(p).ok()) {
            Some(text) => ok(head(&text)),
            None => ok("No values yet: run the notebooks first (run_notebook)."),
        }
    }

    #[tool(description = "Compile the paper with the project's LaTeX engine. Returns whether it worked, the engine, the PDF path, the problems found (file:line: message) and the end of the log.", annotations(read_only_hint = false, destructive_hint = false, idempotent_hint = true, open_world_hint = false))]
    async fn compile(&self) -> Result<CallToolResult, ErrorData> {
        let root = self.root.clone();
        let Some(main) = main_file(&root) else { return refused("This project has no paper to compile: no .tex file has \\documentclass.") };
        let result = tauri::async_runtime::spawn_blocking(move || {
            let _ = generate_style(root.clone()); // the app refreshes scribe-figures.sty before every compile
            compile_blocking(&root, &main).map(|r| (main, r))
        })
        .await
        .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
        match result {
            Ok((main, r)) => {
                let problems = log_problems(&r.log);
                let mut out = format!(
                    "{} {main} with {}.{}\n",
                    if r.ok { "Compiled" } else { "Couldn't compile" },
                    r.engine,
                    r.pdf.as_deref().filter(|_| r.ok).map(|p| format!(" PDF: {p}")).unwrap_or_default()
                );
                if !problems.is_empty() {
                    out.push_str(&format!("\nProblems:\n{}\n", problems.join("\n")));
                }
                if !r.ok {
                    out.push_str(&format!("\nEnd of the log:\n{}", tail(&r.log)));
                }
                ok(out)
            }
            Err(e) => refused(words(e)),
        }
    }

    #[tool(description = "Run a notebook (.py with # %% cells, or .ipynb) the way Scribe does before a compile: figure cells save figures/<id>.pdf, nbval and nbtable export values. Returns the log, which names the Python used.", annotations(read_only_hint = false, destructive_hint = false, idempotent_hint = true, open_world_hint = false))]
    async fn run_notebook(&self, Parameters(args): Parameters<PathArg>) -> Result<CallToolResult, ErrorData> {
        let root = self.root.clone();
        let path = args.path.clone();
        let result = tauri::async_runtime::spawn_blocking(move || run_notebook_blocking(&root, &path))
            .await
            .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
        match result {
            Ok(r) => ok(format!("{} {}.\n\n{}", if r.ok { "Ran" } else { "Failed:" }, args.path, tail(&r.log))),
            Err(e) => refused(words(e)),
        }
    }

    #[tool(description = "Replace the whole content of a file in the project (or create it). The old text is kept in Scribe's History, so the change can be undone there. Prefer edit_file for small changes.", annotations(read_only_hint = false, destructive_hint = true, idempotent_hint = true, open_world_hint = false))]
    async fn write_file(&self, Parameters(args): Parameters<WriteArgs>) -> Result<CallToolResult, ErrorData> {
        match write_file(self.root.clone(), args.path.clone(), args.content) {
            Ok(()) => ok(format!("Wrote {}.", args.path)),
            Err(e) => refused(format!("Can't write {}: {}", args.path, words(e))),
        }
    }

    #[tool(description = "Replace one exact piece of text in a file. The text must appear exactly once; otherwise nothing changes and the reply says why. The old version is kept in Scribe's History.", annotations(read_only_hint = false, destructive_hint = true, idempotent_hint = false, open_world_hint = false))]
    async fn edit_file(&self, Parameters(args): Parameters<EditArgs>) -> Result<CallToolResult, ErrorData> {
        if args.old_text.is_empty() {
            return refused("old_text is empty: give the exact text to replace.");
        }
        let text = match read_file(self.root.clone(), args.path.clone()) {
            Ok(text) => text,
            Err(e) => return refused(format!("Can't read {}: {}", args.path, words(e))),
        };
        match text.matches(&args.old_text).count() {
            0 => refused(format!("old_text isn't in {}. Read the file again; it may have changed.", args.path)),
            1 => {
                let next = text.replacen(&args.old_text, &args.new_text, 1);
                match write_file(self.root.clone(), args.path.clone(), next) {
                    Ok(()) => ok(format!("Edited {}.", args.path)),
                    Err(e) => refused(format!("Can't write {}: {}", args.path, words(e))),
                }
            }
            n => refused(format!("old_text appears {n} times in {}; add surrounding text so it matches once.", args.path)),
        }
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for Scribe {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("scribe", env!("CARGO_PKG_VERSION")))
            .with_instructions(
                "Tools for one Scribe project: a LaTeX paper with the Python notebooks that make its figures \
                 and numbers. Paths are relative to the project folder. \\nbfig{id} includes figures/<id>.pdf \
                 made by a notebook's figure cell; \\nbval{name} prints a value a notebook exported with nbval. \
                 After editing, compile to check the paper still builds.",
            )
    }
}

/// `--mcp --project <dir> [--allow-writes]`: serves until the client closes stdin.
pub fn serve_from_args(args: &[String]) -> Result<(), String> {
    let project = args
        .windows(2)
        .find(|w| w[0] == "--project")
        .map(|w| w[1].clone())
        .ok_or("--mcp needs --project <folder>: the Scribe project the tools work on.")?;
    let root: PathBuf = Path::new(&project).canonicalize().map_err(|e| format!("Can't open the project folder {project}: {e}"))?;
    if !root.is_dir() {
        return Err(format!("{project} isn't a folder."));
    }
    let allow_writes = args.iter().any(|a| a == "--allow-writes");
    let server = Scribe::new(root.to_string_lossy().into_owned(), allow_writes);
    // stdout carries the protocol; anything to say goes to stderr
    eprintln!("Scribe MCP server for {} ({})", root.display(), if allow_writes { "reads and writes" } else { "read-only" });
    tauri::async_runtime::block_on(async move {
        let running = server.serve(rmcp::transport::stdio()).await.map_err(|e| e.to_string())?;
        running.waiting().await.map_err(|e| e.to_string())?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_problems_in_a_log() {
        let log = "./main.tex:12: Undefined control sequence.\nl.12 \\foo\nerror: sections/intro.tex:3: Missing $ inserted\nmain.tex:12: ==> Fatal error occurred\n";
        assert_eq!(log_problems(log), vec!["main.tex:12: Undefined control sequence.", "sections/intro.tex:3: Missing $ inserted"]);
        assert_eq!(log_problems("! Emergency stop.\n"), vec!["Emergency stop."]);
    }

    #[test]
    fn outlines_headings_and_figures() {
        let tex = "\\section{Intro}\n% \\section{Hidden}\nText\n\\begin{figure}[t]\n\\input{results}\n";
        assert_eq!(outline_of(tex), vec!["    1  \\section{Intro}", "    4  \\begin{figure}[t]", "    5  \\input{results}"]);
    }

    #[test]
    fn writes_are_offered_only_when_allowed() {
        let names = |s: &Scribe| s.tool_router.list_all().into_iter().map(|t| t.name.to_string()).collect::<Vec<_>>();
        let read_only = Scribe::new(".".into(), false);
        assert!(!names(&read_only).contains(&"edit_file".to_string()));
        assert!(names(&read_only).contains(&"compile".to_string()));
        let writer = Scribe::new(".".into(), true);
        assert!(names(&writer).contains(&"edit_file".to_string()) && names(&writer).contains(&"write_file".to_string()));
    }

    #[test]
    fn edits_need_one_exact_match_and_stay_inside_the_project() {
        let dir = std::env::temp_dir().join(format!("scribe-mcp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.tex"), "one two two\n").unwrap();
        let server = Scribe::new(dir.canonicalize().unwrap().to_string_lossy().into_owned(), true);
        let text = |r: Result<CallToolResult, ErrorData>| serde_json::to_string(&r.unwrap()).unwrap();
        tauri::async_runtime::block_on(async {
            let edit = |old: &str| EditArgs { path: "a.tex".into(), old_text: old.into(), new_text: "2".into() };
            assert!(text(server.edit_file(Parameters(edit("two"))).await).contains("appears 2 times"));
            assert!(text(server.edit_file(Parameters(edit("three"))).await).contains("isn't in"));
            assert!(text(server.edit_file(Parameters(edit("one"))).await).contains("Edited"));
            let outside = WriteArgs { path: "../escape.tex".into(), content: "x".into() };
            assert!(text(server.write_file(Parameters(outside)).await).contains("Can't write"));
        });
        assert_eq!(std::fs::read_to_string(dir.join("a.tex")).unwrap(), "2 two two\n");
        assert!(!dir.parent().unwrap().join("escape.tex").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
