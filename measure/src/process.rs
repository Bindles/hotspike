//! Host process and editable source-file helpers for the measurement harness.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

pub(crate) struct HostProcess {
    child: Child,
    log: PathBuf,
}

impl HostProcess {
    pub(crate) fn start_with(
        root: &Path,
        port: u16,
        env: &[(&str, &str)],
        log_name: &str,
    ) -> Result<HostProcess, String> {
        Self::start_inner(root, port, env, &[], log_name)
    }

    /// Start a host with these variables removed from its environment, as a
    /// plain `cargo run -p host` from a shell without them would.
    pub(crate) fn start_without(
        root: &Path,
        port: u16,
        remove: &[&str],
        log_name: &str,
    ) -> Result<HostProcess, String> {
        Self::start_inner(root, port, &[], remove, log_name)
    }

    fn start_inner(
        root: &Path,
        port: u16,
        env: &[(&str, &str)],
        remove: &[&str],
        log_name: &str,
    ) -> Result<HostProcess, String> {
        let executable = root
            .join("target/debug")
            .join(format!("host{}", std::env::consts::EXE_SUFFIX));
        if !executable.is_file() {
            return Err(format!(
                "{} is missing; run `cargo build -p host` first",
                executable.display()
            ));
        }
        let directory = root.join("target/measure");
        fs::create_dir_all(&directory)
            .map_err(|error| format!("could not create {}: {error}", directory.display()))?;
        let log = directory.join(format!("{log_name}.log"));
        let stdout = File::create(&log)
            .map_err(|error| format!("could not create {}: {error}", log.display()))?;
        let stderr = stdout
            .try_clone()
            .map_err(|error| format!("could not clone {}: {error}", log.display()))?;
        let mut command = Command::new(&executable);
        command
            .current_dir(root)
            .env("HOTSPIKE_ADDR", format!("127.0.0.1:{port}"))
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr));
        for (key, value) in env {
            command.env(key, value);
        }
        for key in remove {
            command.env_remove(key);
        }
        let child = command
            .spawn()
            .map_err(|error| format!("could not start {}: {error}", executable.display()))?;
        Ok(HostProcess { child, log })
    }

    pub(crate) fn pid(&self) -> u32 {
        self.child.id()
    }

    pub(crate) fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    pub(crate) fn log_tail(&self, lines: usize) -> String {
        let text = self.log_text();
        let all: Vec<&str> = text.lines().collect();
        all[all.len().saturating_sub(lines)..].join("\n")
    }

    pub(crate) fn log_text(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// Waits for the host to exit on its own and returns its status code.
    pub(crate) fn wait_exit(&mut self, timeout: Duration) -> Option<i32> {
        let started = Instant::now();
        while started.elapsed() < timeout {
            match self.child.try_wait() {
                Ok(Some(status)) => return status.code(),
                Ok(None) => thread::sleep(Duration::from_millis(50)),
                Err(_) => return None,
            }
        }
        None
    }
}

impl Drop for HostProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub(crate) struct SourceFile {
    path: PathBuf,
    original: String,
}

impl SourceFile {
    pub(crate) fn open(path: PathBuf) -> Result<SourceFile, String> {
        let original = fs::read_to_string(&path)
            .map_err(|error| format!("could not read {}: {error}", path.display()))?;
        Ok(SourceFile { path, original })
    }

    pub(crate) fn original(&self) -> &str {
        &self.original
    }

    pub(crate) fn read(&self) -> Result<String, String> {
        fs::read_to_string(&self.path)
            .map_err(|error| format!("could not read {}: {error}", self.path.display()))
    }

    pub(crate) fn write(&self, content: &str) -> Result<(), String> {
        atomic_write(&self.path, content)
    }

    pub(crate) fn replace(&self, old: &str, new: &str) -> Result<(), String> {
        let raw = self.read()?;
        let crlf = raw.contains("\r\n");
        let current = if crlf { raw.replace("\r\n", "\n") } else { raw };
        if !current.contains(old) {
            return Err(format!(
                "source anchor not found in {}: {old:?}",
                self.path.display()
            ));
        }
        let updated = current.replacen(old, new, 1);
        self.write(&with_line_endings(updated, crlf))
    }

    pub(crate) fn set_const(&self, name: &str, value: &str) -> Result<(), String> {
        let raw = self.read()?;
        let crlf = raw.contains("\r\n");
        let current = if crlf { raw.replace("\r\n", "\n") } else { raw };
        let marker = format!("const {name}: &str = \"");
        let mut out = String::with_capacity(current.len());
        let mut found = false;
        for line in current.split_inclusive('\n') {
            if line.trim_start().starts_with(&marker) {
                let indent = &line[..line.len() - line.trim_start().len()];
                out.push_str(&format!("{indent}const {name}: &str = \"{value}\";\n"));
                found = true;
            } else {
                out.push_str(line);
            }
        }
        if !found {
            return Err(format!("const {name} not found in {}", self.path.display()));
        }
        self.write(&with_line_endings(out, crlf))
    }
}

/// Restores the file's original line-ending style after an edit. Anchors use
/// `\n`, so a Windows checkout with CRLF is normalized before matching.
fn with_line_endings(content: String, crlf: bool) -> String {
    if crlf {
        content.replace('\n', "\r\n")
    } else {
        content
    }
}

impl Drop for SourceFile {
    fn drop(&mut self) {
        let _ = atomic_write(&self.path, &self.original);
    }
}

fn atomic_write(path: &Path, content: &str) -> Result<(), String> {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "source".to_string());
    let temporary = path.with_file_name(format!(".{name}.measuretmp"));
    fs::write(&temporary, content)
        .map_err(|error| format!("could not write {}: {error}", temporary.display()))?;
    let mut last_error = None;
    for _ in 0..20 {
        match fs::rename(&temporary, path) {
            Ok(()) => return Ok(()),
            Err(error) => {
                last_error = Some(error);
                thread::sleep(Duration::from_millis(25));
            }
        }
    }
    let _ = fs::remove_file(&temporary);
    Err(format!(
        "could not replace {}: {}",
        path.display(),
        last_error
            .map(|error| error.to_string())
            .unwrap_or_else(|| "unknown error".to_string())
    ))
}
