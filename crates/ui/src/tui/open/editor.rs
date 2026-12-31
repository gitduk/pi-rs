//! Desktop handlers and editor-specific arguments for jumping to a file location.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use super::{FileLoc, FileOpen, FileTarget};
use crate::tui::term::external_editor;

fn desktop_available() -> bool {
    ["WAYLAND_DISPLAY", "DISPLAY"]
        .into_iter()
        .any(|key| std::env::var_os(key).is_some_and(|value| !value.is_empty()))
}

pub(super) async fn open_file(target: FileTarget) -> FileOpen {
    if !desktop_available() {
        return Ok(Some(target));
    }
    let label = target.path.display().to_string();
    if target.loc.line.is_some()
        && let Some((program, mut args)) = gui_editor(&target.path).await
    {
        args.extend(editor_args(&program, &target.path, target.loc));
        return spawn_detached(&program, &args, &label).await;
    }
    spawn_detached("xdg-open", &[target.path.into_os_string()], &label).await
}

/// Opens a URL with the desktop handler off the terminal's loop.
pub(super) async fn open_url(url: String) -> FileOpen {
    if !desktop_available() {
        return Err(format!("no desktop session to open {url}"));
    }
    let arg = OsString::from(&url);
    spawn_detached("xdg-open", &[arg], &url).await
}

async fn spawn_detached(program: &str, args: &[OsString], label: &str) -> FileOpen {
    let mut open = tokio::process::Command::new(program);
    open.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // The handler can outlive the terminal. Tokio can stop waiting at exit.
    #[cfg(unix)]
    open.process_group(0);
    let status = open
        .status()
        .await
        .map_err(|e| format!("could not open {label} with {program}: {e}"))?;
    if !status.success() {
        return Err(format!("{program} could not open {label} ({status})"));
    }
    Ok(None)
}

#[derive(Clone, Copy)]
enum JumpStyle {
    GotoColon,
    Colon,
    PlusCursor,
    PlusComma,
    PlusColon,
    PlusLine,
    JetBrains,
}

struct EditorSpec {
    style: JumpStyle,
    gui: bool,
}

// Single source of truth for supported editors: both GUI detection and CLI flags read here.
fn editor_spec(program: &str) -> Option<EditorSpec> {
    let name = Path::new(program)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(program);
    let kind = name
        .strip_suffix(".exe")
        .or_else(|| name.strip_suffix(".EXE"))
        .unwrap_or(name)
        .to_ascii_lowercase();
    let (style, gui) = match kind.as_str() {
        "winc" | "code" | "code-insiders" | "codium" | "vscodium" | "cursor" | "windsurf"
        | "trae" | "antigravity" | "agy" => (JumpStyle::GotoColon, true),
        "zed" | "zeditor" | "subl" | "sublime_text" => (JumpStyle::Colon, true),
        "hx" | "helix" => (JumpStyle::Colon, false),
        "gvim" | "mvim" => (JumpStyle::PlusCursor, true),
        "nvim" | "vim" | "vi" | "view" => (JumpStyle::PlusCursor, false),
        "nano" => (JumpStyle::PlusComma, false),
        "emacs" | "emacsclient" => (JumpStyle::PlusColon, false),
        "less" | "most" => (JumpStyle::PlusLine, false),
        "idea" | "pycharm" | "goland" | "webstorm" | "clion" | "rustrover" | "rider"
        | "phpstorm" => (JumpStyle::JetBrains, true),
        _ => return None,
    };
    Some(EditorSpec { style, gui })
}

/// Builds editor arguments that open `path` and jump to `loc` when supported.
pub(in crate::tui) fn editor_args(program: &str, path: &Path, loc: FileLoc) -> Vec<OsString> {
    let mut path = path.as_os_str().to_owned();
    let Some(line) = loc.line else {
        return vec![path];
    };
    let Some(spec) = editor_spec(program) else {
        return vec![path];
    };
    let mut args = Vec::with_capacity(2);
    match spec.style {
        JumpStyle::GotoColon | JumpStyle::Colon => {
            if matches!(spec.style, JumpStyle::GotoColon) {
                args.push("-g".into());
            }
            path.push(match loc.col {
                Some(col) => format!(":{line}:{col}"),
                None => format!(":{line}"),
            });
        }
        JumpStyle::JetBrains => {
            args.extend(["--line".into(), line.to_string().into()]);
            if let Some(col) = loc.col {
                args.extend(["--column".into(), col.to_string().into()]);
            }
        }
        JumpStyle::PlusCursor
        | JumpStyle::PlusComma
        | JumpStyle::PlusColon
        | JumpStyle::PlusLine => {
            let jump = match (spec.style, loc.col) {
                (JumpStyle::PlusCursor, Some(col)) => format!("+call cursor({line},{col})"),
                (JumpStyle::PlusComma, Some(col)) => format!("+{line},{col}"),
                (JumpStyle::PlusColon, Some(col)) => format!("+{line}:{col}"),
                _ => format!("+{line}"),
            };
            args.push(jump.into());
        }
    }
    args.push(path);
    args
}

async fn gui_editor(path: &Path) -> Option<(String, Vec<OsString>)> {
    let (configured, args) = external_editor();
    if editor_spec(&configured).is_some_and(|spec| spec.gui) {
        return Some((configured, args.into_iter().map(OsString::from).collect()));
    }
    let desktop = match xdg_mime("filetype", &path.to_string_lossy()).await {
        Some(mime) => xdg_mime("default", &mime).await,
        None => None,
    };
    let desktop = match desktop {
        Some(id) => id,
        None => xdg_mime("default", "text/plain").await?,
    };
    let program = desktop_exec_program(&desktop)?;
    editor_spec(&program)
        .is_some_and(|spec| spec.gui)
        .then_some((program, Vec::new()))
}

async fn xdg_mime(query: &str, value: &str) -> Option<String> {
    let out = tokio::process::Command::new("xdg-mime")
        .args(["query", query, value])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn desktop_exec_program(desktop_id: &str) -> Option<String> {
    let mut dirs = Vec::new();
    if let Some(home) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(home).join("applications"));
    } else if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(home).join(".local/share/applications"));
    }
    if let Some(data_dirs) = std::env::var_os("XDG_DATA_DIRS").filter(|v| !v.is_empty()) {
        for dir in std::env::split_paths(&data_dirs) {
            dirs.push(dir.join("applications"));
        }
    } else {
        dirs.push(PathBuf::from("/usr/local/share/applications"));
        dirs.push(PathBuf::from("/usr/share/applications"));
    }
    let file = dirs
        .into_iter()
        .map(|d| d.join(desktop_id))
        .find(|p| p.is_file())?;
    let content = std::fs::read_to_string(file).ok()?;
    let mut in_entry = false;
    for line in content.lines() {
        let line = line.trim();
        if line.starts_with('[') && line.ends_with(']') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if in_entry && let Some(exec) = line.strip_prefix("Exec=") {
            return first_exec_token(exec);
        }
    }
    None
}

fn first_exec_token(exec: &str) -> Option<String> {
    let exec = exec.trim_start();
    if let Some(rest) = exec.strip_prefix('"') {
        let end = rest.find('"')?;
        let token = &rest[..end];
        return (!token.is_empty()).then(|| token.to_string());
    }
    exec.split_whitespace().next().map(str::to_owned)
}
