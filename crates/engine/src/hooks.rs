//! "Run external program" hooks, e.g. to unpack a finished download.
//!
//! The command line is split into arguments first and placeholders are
//! substituted afterwards, and the program is started directly rather than
//! through a shell. A torrent's name is untrusted input; this way it can
//! only ever be one argument, never a second command.

use std::path::Path;
use std::process::{Command, Stdio};

use crate::metainfo::Metainfo;

/// What the placeholders stand for.
pub(crate) struct HookInfo {
    /// `%N`
    pub name: String,
    /// `%F`: the downloaded file, or the root folder of a multi-file torrent.
    pub content_path: String,
    /// `%D`
    pub save_path: String,
    /// `%C`
    pub file_count: usize,
    /// `%Z`
    pub size: u64,
    /// `%I`
    pub info_hash: String,
}

impl HookInfo {
    pub fn new(meta: &Metainfo, save_dir: &Path) -> HookInfo {
        let root = meta.files.first().and_then(|f| f.path.components().next());
        let content = root.map_or_else(|| save_dir.to_path_buf(), |c| save_dir.join(c));
        HookInfo {
            name: meta.name.clone(),
            content_path: content.to_string_lossy().into_owned(),
            save_path: save_dir.to_string_lossy().into_owned(),
            file_count: meta.files.len(),
            size: meta.total_length,
            info_hash: crate::hex(&meta.info_hash),
        }
    }
}

/// Split a command line on whitespace; double quotes group and are removed.
fn split(command: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let (mut quoted, mut started) = (false, false);
    for c in command.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                started = true;
            }
            c if c.is_whitespace() && !quoted => {
                if started {
                    args.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            c => {
                current.push(c);
                started = true;
            }
        }
    }
    if started {
        args.push(current);
    }
    args
}

fn expand(arg: &str, info: &HookInfo) -> String {
    let mut out = String::with_capacity(arg.len());
    let mut chars = arg.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        match chars.clone().next() {
            Some('N') => out.push_str(&info.name),
            Some('F') | Some('R') => out.push_str(&info.content_path),
            Some('D') => out.push_str(&info.save_path),
            Some('C') => out.push_str(&info.file_count.to_string()),
            Some('Z') => out.push_str(&info.size.to_string()),
            Some('I') => out.push_str(&info.info_hash),
            _ => {
                out.push('%');
                continue;
            }
        }
        chars.next();
    }
    out
}

/// The program and arguments `command` stands for, placeholders filled in.
pub(crate) fn build(command: &str, info: &HookInfo) -> Option<(String, Vec<String>)> {
    let mut parts = split(command).into_iter();
    let program = parts.next()?;
    Some((program, parts.map(|a| expand(&a, info)).collect()))
}

/// Start the program and leave it running; failures are not the torrent's problem.
pub(crate) fn run(command: &str, info: &HookInfo) {
    let Some((program, args)) = build(command, info) else { return };
    let mut cmd = Command::new(program);
    cmd.args(args).current_dir(&info.save_path).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let _ = cmd.spawn();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_then_substitutes() {
        let info = HookInfo {
            name: "My Show & more".into(),
            content_path: r"D:\dl\My Show & more".into(),
            save_path: r"D:\dl".into(),
            file_count: 3,
            size: 42,
            info_hash: "ab".repeat(20),
        };
        let (program, args) =
            build(r#""C:\Program Files\7-Zip\7z.exe" x "%F\*.rar" -o"%F" -y %C %Z %I 100%"#, &info).unwrap();
        assert_eq!(program, r"C:\Program Files\7-Zip\7z.exe");
        assert_eq!(
            args,
            ["x", r"D:\dl\My Show & more\*.rar", r"-oD:\dl\My Show & more", "-y", "3", "42", &"ab".repeat(20), "100%"]
        );
        // A hostile name stays a single argument.
        let evil = HookInfo { name: "x\" & calc.exe & \"".into(), ..info };
        let (_, args) = build("notify %N done", &evil).unwrap();
        assert_eq!(args, ["x\" & calc.exe & \"", "done"]);
        assert!(build("   ", &evil).is_none());
    }
}
