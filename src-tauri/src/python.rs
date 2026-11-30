//! Which Python a project runs: the one set in its settings, else its own virtual environment
//! (.venv, venv, env), else an activated one (VIRTUAL_ENV, CONDA_PREFIX), else python3 / python
//! (/ py -3 on Windows) from PATH. The kernel, notebook runs, Run File and the language server
//! all use it, so `import` means the same thing everywhere.

use crate::{tool_command, user_error};
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Serialize, Clone, Debug)]
pub struct PythonInfo {
    /// The interpreter's own path (sys.executable).
    pub path: String,
    /// "3.12.4"
    pub version: String,
    /// Where it came from: "setting", ".venv", "venv", "env", "VIRTUAL_ENV", "conda" or "PATH".
    pub source: String,
    /// The virtual environment it belongs to, when it is one.
    #[serde(skip)]
    pub venv: Option<PathBuf>,
}

impl PythonInfo {
    /// "/proj/.venv/bin/python (3.12.4, from .venv)"
    pub fn describe(&self) -> String {
        let from = if self.source == "PATH" { "from PATH".to_string() } else if self.source == "setting" { "set for this project".to_string() } else { format!("from {}", self.source) };
        format!("{} ({}, {from})", self.path, self.version)
    }

    /// A command running this interpreter. A virtual environment's own bin folder goes first on
    /// PATH and VIRTUAL_ENV is set, as `activate` would, so tools it installed (pip, say) are found.
    pub fn command(&self) -> Command {
        let mut cmd = tool_command(&self.path);
        cmd.env_remove("PYTHONHOME");
        if let Some(venv) = &self.venv {
            let bin = venv.join(if cfg!(windows) { "Scripts" } else { "bin" });
            let path = std::env::var_os("PATH").unwrap_or_default();
            let joined = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&path))).unwrap_or(path);
            cmd.env("PATH", joined).env("VIRTUAL_ENV", venv);
        }
        cmd
    }
}

/// Runs `cmd` and returns its output, or None when it fails to start or outlives `limit` (it is
/// killed then). Output is read on other threads, so a chatty program can't fill a pipe and stall.
pub fn output_within(mut cmd: Command, limit: Duration) -> Option<std::process::Output> {
    use std::io::Read;
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().ok()?;
    let mut out = child.stdout.take()?;
    let mut err = child.stderr.take()?;
    let out_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = out.read_to_end(&mut buf);
        buf
    });
    let err_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = err.read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + limit;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(15)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    Some(std::process::Output { status, stdout: out_thread.join().unwrap_or_default(), stderr: err_thread.join().unwrap_or_default() })
}

const PROBE: &str = "import sys; print(sys.executable); print(sys.version.split()[0])";

/// Starts `program` (plus `args`, e.g. `py -3`) and asks it where it lives and its version.
/// The Microsoft Store's python3 stub and other broken interpreters answer None.
fn probe(program: &Path, args: &[&str]) -> Option<(String, String)> {
    let mut cmd = tool_command(program);
    cmd.args(args).args(["-c", PROBE]).env_remove("PYTHONHOME");
    let out = output_within(cmd, Duration::from_secs(5))?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut lines = text.lines();
    let exe = lines.next()?.trim().to_string();
    let version = lines.next()?.trim().to_string();
    (!exe.is_empty() && version.starts_with('3')).then_some((exe, version))
}

fn venv_python(venv: &Path) -> PathBuf {
    if cfg!(windows) { venv.join("Scripts").join("python.exe") } else { venv.join("bin").join("python") }
}

/// The project's `python` setting from .scribe/settings.json ("" when unset).
fn python_setting(root_dir: &Path) -> String {
    std::fs::read_to_string(root_dir.join(".scribe/settings.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|v| v.get("python").and_then(|p| p.as_str()).map(|p| p.trim().to_string()))
        .unwrap_or_default()
}

/// A folder that is a virtual environment: it has pyvenv.cfg (or conda-meta) and a Python in it.
fn is_env(dir: &Path) -> bool {
    (dir.join("pyvenv.cfg").is_file() || dir.join("conda-meta").is_dir()) && venv_python(dir).is_file()
}

fn find(root_dir: &Path) -> Result<PythonInfo, String> {
    let info = |(path, version): (String, String), source: &str, venv: Option<PathBuf>| PythonInfo { path, version, source: source.into(), venv };

    let setting = python_setting(root_dir);
    if !setting.is_empty() {
        let given = Path::new(&setting);
        let program = if given.is_absolute() || setting.contains(['/', '\\']) { root_dir.join(given) } else { given.to_path_buf() };
        let venv = program.parent().and_then(Path::parent).filter(|dir| is_env(dir)).map(Path::to_path_buf);
        return probe(&program, &[]).map(|found| info(found, "setting", venv)).ok_or_else(|| {
            user_error(
                "python-setting",
                format!("The Python set for this project ({setting}) doesn't start."),
                "Settings > Python > Interpreter: choose another one, or Detect to let Scribe find one.",
            )
        });
    }

    for name in [".venv", "venv", "env"] {
        let dir = root_dir.join(name);
        if is_env(&dir) {
            if let Some(found) = probe(&venv_python(&dir), &[]) {
                return Ok(info(found, name, Some(dir)));
            }
        }
    }

    for (var, source) in [("VIRTUAL_ENV", "VIRTUAL_ENV"), ("CONDA_PREFIX", "conda")] {
        let Some(dir) = std::env::var_os(var).map(PathBuf::from) else { continue };
        let exe = if cfg!(windows) && source == "conda" { dir.join("python.exe") } else { venv_python(&dir) };
        if let Some(found) = probe(&exe, &[]) {
            return Ok(info(found, source, Some(dir)));
        }
    }

    let mut candidates: Vec<(&str, &[&str])> = vec![("python3", &[]), ("python", &[])];
    if cfg!(windows) {
        candidates.push(("py", &["-3"]));
    }
    for (program, args) in candidates {
        if let Some(found) = probe(Path::new(program), args) {
            return Ok(info(found, "PATH", None));
        }
    }
    Err(user_error(
        "no-python",
        "No Python 3 found.",
        if cfg!(target_os = "macos") {
            "Install it from python.org or with Homebrew (brew install python), then restart Scribe. Or set one in Settings > Python."
        } else if cfg!(windows) {
            "Install it from python.org (tick \"Add python.exe to PATH\") or with winget install Python.Python.3.12, then restart Scribe."
        } else {
            "Install python3 with your package manager, then restart Scribe. Or set one in Settings > Python."
        },
    ))
}

/// Found interpreters per project root, with the setting they were found for.
static FOUND: Mutex<Option<HashMap<PathBuf, (String, PythonInfo)>>> = Mutex::new(None);

/// The project's Python, found once and remembered until its setting changes or it disappears.
pub fn project_python(root_dir: &Path) -> Result<PythonInfo, String> {
    let setting = python_setting(root_dir);
    {
        let found = FOUND.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((was, info)) = found.as_ref().and_then(|m| m.get(root_dir)) {
            if *was == setting && Path::new(&info.path).is_file() {
                return Ok(info.clone());
            }
        }
    }
    let info = find(root_dir)?;
    FOUND
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(Default::default)
        .insert(root_dir.to_path_buf(), (setting, info.clone()));
    Ok(info)
}

pub fn forget(root_dir: &Path) {
    if let Some(map) = FOUND.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        map.remove(root_dir);
    }
}

/// pip's name for a module that doesn't share it.
fn pip_name(module: &str) -> &str {
    match module {
        "sklearn" => "scikit-learn",
        "cv2" => "opencv-python",
        "PIL" => "Pillow",
        "yaml" => "PyYAML",
        "bs4" => "beautifulsoup4",
        "skimage" => "scikit-image",
        "dateutil" => "python-dateutil",
        other => other,
    }
}

/// For output that ends in `ModuleNotFoundError: No module named 'x'`: which interpreter ran and
/// how to install x into that one (the usual cause is a package installed for another Python).
pub fn missing_module_hint(output: &str, python: &PythonInfo) -> Option<String> {
    let at = output.rfind("No module named '")? + "No module named '".len();
    let module = output[at..].split(['\'', '.']).next()?.to_string();
    if module.is_empty() {
        return None;
    }
    Some(format!(
        "\n[Scribe] {module} isn't installed for the Python this project runs:\n  {}\nInstall it there with:\n  \"{}\" -m pip install {}\n",
        python.describe(),
        python.path,
        pip_name(&module),
    ))
}

#[tauri::command]
pub async fn python_info(root: String, refresh: Option<bool>) -> Result<PythonInfo, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let root_dir = Path::new(&root).canonicalize().map_err(|e| format!("Can't open the project folder {root}: {e}"))?;
        if refresh == Some(true) {
            forget(&root_dir);
        }
        project_python(&root_dir)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_projects_virtual_environment() {
        let Ok(system) = find(&std::env::temp_dir()) else { return }; // no Python here
        let dir = std::env::temp_dir().join(format!("scribe-venv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let made = tool_command(&system.path).args(["-m", "venv", "--without-pip", ".venv"]).current_dir(&dir).status().unwrap();
        assert!(made.success());
        let found = project_python(&dir).unwrap();
        assert_eq!(found.source, ".venv");
        assert!(found.venv.is_some());
        let canonical = |p: &str| Path::new(p).canonicalize().unwrap_or_else(|_| PathBuf::from(p));
        assert!(canonical(&found.path).starts_with(dir.canonicalize().unwrap()) || found.path.contains(".venv"), "{}", found.path);

        // a setting that doesn't run is reported, not quietly replaced
        std::fs::create_dir_all(dir.join(".scribe")).unwrap();
        std::fs::write(dir.join(".scribe/settings.json"), r#"{"python":"no/such/python"}"#).unwrap();
        let err: serde_json::Value = serde_json::from_str(&project_python(&dir).unwrap_err()).unwrap();
        assert_eq!(err["code"], "python-setting");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_modules_name_the_interpreter_and_the_pip_package() {
        let python = PythonInfo { path: "/p/.venv/bin/python".into(), version: "3.12.1".into(), source: ".venv".into(), venv: None };
        let hint = missing_module_hint("Traceback…\nModuleNotFoundError: No module named 'sklearn.linear_model'", &python).unwrap();
        assert!(hint.contains("\"/p/.venv/bin/python\" -m pip install scikit-learn"), "{hint}");
        assert!(hint.contains("from .venv"));
        assert!(missing_module_hint("all good", &python).is_none());
    }

    #[test]
    fn a_slow_program_is_stopped() {
        if cfg!(windows) {
            return;
        }
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 5"]);
        let started = Instant::now();
        assert!(output_within(cmd, Duration::from_millis(300)).is_none());
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
