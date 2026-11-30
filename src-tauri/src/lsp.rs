//! The Python language server: BasedPyright, Pyright or python-lsp-server, run over stdio in the
//! project folder. This side only finds the server, frames messages (`Content-Length` headers)
//! and passes them through; the page speaks the protocol (src/lsp.ts). Like the terminal, it is
//! a program the user installed running with the project as its workspace, so it is not sandboxed
//! by `resolve()`.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use tauri::Emitter;

/// The servers we know, best first: (choice name, program, arguments).
const SERVERS: &[(&str, &str, &[&str])] = &[
    ("basedpyright", "basedpyright-langserver", &["--stdio"]),
    ("pyright", "pyright-langserver", &["--stdio"]),
    ("pylsp", "pylsp", &[]),
];

struct Server {
    id: u64,
    child: Child,
    stdin: ChildStdin,
}

static SERVER: Mutex<Option<Server>> = Mutex::new(None);
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Where `lsp_install` puts BasedPyright: a virtual environment of its own in the tools folder,
/// so it needs neither Node nor write access to the user's Python.
fn venv_dir() -> PathBuf {
    crate::tools_dir().join("python-lsp")
}

fn venv_bin(program: &str) -> PathBuf {
    if cfg!(windows) {
        venv_dir().join("Scripts").join(format!("{program}.exe"))
    } else {
        venv_dir().join("bin").join(program)
    }
}

/// `program` on PATH, without running it (a language server started with `--version` might wait
/// on stdin instead of answering).
fn on_path(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let names: Vec<String> = if cfg!(windows) {
        ["exe", "cmd", "bat"].iter().map(|ext| format!("{program}.{ext}")).collect()
    } else {
        vec![program.to_string()]
    };
    std::env::split_paths(&path)
        .flat_map(|dir| names.iter().map(move |name| dir.join(name)))
        .find(|candidate| candidate.is_file())
}

fn locate(program: &str) -> Option<PathBuf> {
    let installed = venv_bin(program);
    if installed.is_file() {
        return Some(installed);
    }
    on_path(program)
}

/// The server to run for `choice` ("auto" or one of the names in SERVERS): its name, program and
/// arguments.
fn find_server(choice: &str) -> Option<(&'static str, PathBuf, &'static [&'static str])> {
    SERVERS
        .iter()
        .filter(|(name, _, _)| choice == "auto" || choice == *name)
        .find_map(|(name, program, args)| locate(program).map(|path| (*name, path, *args)))
}

/// Reads one `Content-Length` framed message; None at the end of the stream.
fn read_message(reader: &mut impl BufRead) -> Option<String> {
    let mut length = None;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).ok()? == 0 {
            return None;
        }
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse::<usize>().ok();
            }
        }
    }
    let mut body = vec![0; length?];
    reader.read_exact(&mut body).ok()?;
    Some(String::from_utf8_lossy(&body).into_owned())
}

fn frame(message: &str) -> Vec<u8> {
    let mut out = format!("Content-Length: {}\r\n\r\n", message.len()).into_bytes();
    out.extend_from_slice(message.as_bytes());
    out
}

#[derive(serde::Serialize, Clone)]
struct Packet {
    session: u64,
    text: String,
}

#[derive(serde::Serialize)]
pub struct Started {
    /// Tells the page which messages belong to this server and not one it replaced.
    session: u64,
    name: String,
    path: String,
}

fn stop_server(slot: &mut Option<Server>) {
    if let Some(mut server) = slot.take() {
        let _ = server.child.kill();
        let _ = server.child.wait();
    }
}

/// Starts the language server for the project at `root`, replacing any that is running.
/// `choice` is "auto" or a server name. Ok(None) when no such server is installed.
#[tauri::command]
pub fn lsp_start(app: tauri::AppHandle, root: String, choice: String) -> Result<Option<Started>, String> {
    let mut slot = SERVER.lock().map_err(|e| e.to_string())?;
    stop_server(&mut slot);
    let Some((name, path, args)) = find_server(&choice) else { return Ok(None) };
    let root_dir = Path::new(&root).canonicalize().map_err(|e| e.to_string())?;
    let mut child = crate::tool_command(&path)
        .args(args)
        .current_dir(&root_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let stdin = child.stdin.take().ok_or("no stdin")?;
    let stdout = child.stdout.take().ok_or("no stdout")?;
    let stderr = child.stderr.take().ok_or("no stderr")?;
    let session = NEXT_ID.fetch_add(1, Ordering::Relaxed);

    let out_app = app.clone();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        while let Some(text) = read_message(&mut reader) {
            let _ = out_app.emit("lsp-message", Packet { session, text });
        }
        // Only clear the slot if it still holds this server; a newer one may have replaced it.
        if let Ok(mut slot) = SERVER.lock() {
            if slot.as_ref().is_some_and(|s| s.id == session) {
                stop_server(&mut slot);
            }
        }
        let _ = out_app.emit("lsp-exit", session);
    });
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            let _ = app.emit("lsp-log", Packet { session, text: line });
        }
    });

    *slot = Some(Server { id: session, child, stdin });
    Ok(Some(Started { session, name: name.to_string(), path: path.to_string_lossy().into_owned() }))
}

/// Sends one JSON-RPC message (already serialised) to the running server.
#[tauri::command]
pub fn lsp_send(message: String) -> Result<(), String> {
    let mut slot = SERVER.lock().map_err(|e| e.to_string())?;
    let server = slot.as_mut().ok_or("the language server is not running")?;
    server.stdin.write_all(&frame(&message)).map_err(|e| e.to_string())?;
    server.stdin.flush().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn lsp_stop() -> Result<(), String> {
    stop_server(&mut *SERVER.lock().map_err(|e| e.to_string())?);
    Ok(())
}

/// Installs BasedPyright into its own virtual environment in the tools folder. The pip package
/// carries its own Node, so the user needs only Python. Returns pip's output.
#[tauri::command]
pub async fn lsp_install() -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(|| {
        let python = crate::find_python()?;
        let venv = venv_dir();
        std::fs::create_dir_all(crate::tools_dir()).map_err(|e| e.to_string())?;
        let mut log = String::new();
        let mut step = |program: &Path, args: &[&str]| -> Result<(), String> {
            let out = crate::tool_command(program).args(args).output().map_err(|e| format!("{}: {e}", program.display()))?;
            log.push_str(&String::from_utf8_lossy(&out.stdout));
            log.push_str(&String::from_utf8_lossy(&out.stderr));
            if out.status.success() { Ok(()) } else { Err(log.clone()) }
        };
        if !venv_bin("python").is_file() && !venv_bin("python3").is_file() {
            step(Path::new(&python), &["-m", "venv", &venv.to_string_lossy()])?;
        }
        let venv_python = if venv_bin("python3").is_file() { venv_bin("python3") } else { venv_bin("python") };
        step(&venv_python, &["-m", "pip", "install", "--upgrade", "--disable-pip-version-check", "basedpyright"])?;
        if !venv_bin("basedpyright-langserver").is_file() {
            return Err(format!("{log}\nThe install finished but basedpyright-langserver is missing."));
        }
        Ok(log)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip() {
        let a = r#"{"jsonrpc":"2.0","id":1,"result":"é"}"#;
        let b = r#"{"jsonrpc":"2.0","method":"x"}"#;
        let mut bytes = frame(a);
        bytes.extend(b"Content-Type: application/vscode-jsonrpc; charset=utf-8\r\n");
        bytes.extend(frame(b));
        let mut reader = BufReader::new(&bytes[..]);
        assert_eq!(read_message(&mut reader).as_deref(), Some(a));
        assert_eq!(read_message(&mut reader).as_deref(), Some(b));
        assert_eq!(read_message(&mut reader), None);
    }
}
