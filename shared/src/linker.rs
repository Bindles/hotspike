//! Worker-linker policy shared by the host and the measurement harness.
//!
//! On windows-gnu cargo defaults to the WinLibs GNU ld, which links the worker
//! roughly 0.13-0.17 s slower than the rust-lld shipped with the toolchain
//! (`PORTABILITY.md` records the A/B). A host started by hand used to inherit
//! that default unless the developer exported the linker variable, so a plain
//! `cargo run -p host` reloaded about 0.15 s slower than a measured run.
//!
//! Both binaries now call [`choose_worker_linker`]. An explicit environment
//! value always wins; otherwise rust-lld is selected when the toolchain ships
//! it, and the caller applies it to its cargo children. Keeping the variable,
//! the probe and the labels here means the two copies cannot drift.

use std::path::{Path, PathBuf};
// `apply` names Command on every platform; only rust_lld_path calls it
// conditionally. Keeping the import unconditional is what makes the module
// compile off Windows.
use std::process::Command;

pub const WORKER_LINKER_ENV: &str = "CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER";

const SELECTED_LABEL: &str = "rust-lld (selected automatically)";
#[cfg(all(windows, target_env = "gnu"))]
const MISSING_LABEL: &str = "system default (rust-lld not found)";

/// The linker choice and its status label. `value` is the executable to give
/// cargo; `None` means "inherit cargo's target default".
#[derive(Clone, Debug)]
pub struct WorkerLinker {
    value: Option<PathBuf>,
    name: String,
    label: String,
}

impl WorkerLinker {
    /// Stable short identity (`rust-lld`, a program name, or `system default`)
    /// for comparing reports; never used as display copy.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Human-readable line for startup output and `/__hot/status.json`.
    pub fn label(&self) -> &str {
        &self.label
    }

    /// Apply the choice to one cargo command without mutating this process.
    /// The host uses this for every worker build, so a hand-started host and a
    /// supervised one take exactly the same path.
    pub fn apply(&self, command: &mut Command) {
        if let Some(value) = &self.value {
            command.env(WORKER_LINKER_ENV, value);
        }
    }

    /// Export the choice to this process so every child inherits it. The
    /// harness calls this once before starting any thread or child.
    pub fn export(&self) {
        if let Some(value) = &self.value {
            std::env::set_var(WORKER_LINKER_ENV, value);
        }
    }
}

/// Read the environment and pick the worker linker. Call once, early: the
/// choice is cached in the returned value and must not change mid-run.
pub fn choose_worker_linker() -> WorkerLinker {
    if let Some(value) = std::env::var_os(WORKER_LINKER_ENV).filter(|value| !value.is_empty()) {
        let value = PathBuf::from(value);
        let (label, name) = describe_environment(&value);
        return WorkerLinker {
            value: Some(value),
            name,
            label,
        };
    }
    toolchain_worker_linker()
}

/// The choice the toolchain alone implies, ignoring any explicit environment
/// value. The harness uses it to know what a host started with the variable
/// removed must report; it does not mutate anything.
pub fn toolchain_worker_linker() -> WorkerLinker {
    #[cfg(all(windows, target_env = "gnu"))]
    {
        match rust_lld_path() {
            Some(path) => WorkerLinker {
                value: Some(path),
                name: "rust-lld".to_string(),
                label: SELECTED_LABEL.to_string(),
            },
            None => WorkerLinker {
                value: None,
                name: "system default".to_string(),
                label: MISSING_LABEL.to_string(),
            },
        }
    }
    #[cfg(not(all(windows, target_env = "gnu")))]
    {
        WorkerLinker {
            value: None,
            name: "system default".to_string(),
            label: "system default".to_string(),
        }
    }
}

/// An explicit setting is named by the program the user chose, so the status
/// line still shows which linker ran.
fn describe_environment(path: &Path) -> (String, String) {
    let name = path
        .file_stem()
        .and_then(|name| name.to_str())
        .or_else(|| path.file_name().and_then(|name| name.to_str()))
        .unwrap_or("explicit linker");
    (format!("{name} (from the environment)"), name.to_string())
}

/// The rust-lld shipped with the active toolchain. `rustc --print sysroot`
/// follows rustup's toolchain override, so the linker matches the compiler
/// that builds the worker rather than whatever is first on PATH.
#[cfg(all(windows, target_env = "gnu"))]
fn rust_lld_path() -> Option<PathBuf> {
    let output = Command::new("rustc")
        .args(["--print", "sysroot"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let sysroot = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if sysroot.is_empty() {
        return None;
    }
    let candidate = Path::new(&sysroot).join("lib/rustlib/x86_64-pc-windows-gnu/bin/rust-lld.exe");
    candidate.is_file().then_some(candidate)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn environment_label_names_the_program() {
        let (label, name) = describe_environment(Path::new("C:/toolchain/bin/rust-lld.exe"));
        assert_eq!(label, "rust-lld (from the environment)");
        assert_eq!(name, "rust-lld");
    }

    #[test]
    fn environment_label_handles_a_bare_name() {
        let (label, name) = describe_environment(Path::new("x86_64-w64-mingw32-gcc"));
        assert_eq!(label, "x86_64-w64-mingw32-gcc (from the environment)");
        assert_eq!(name, "x86_64-w64-mingw32-gcc");
    }

    #[test]
    fn an_explicit_value_wins() {
        let previous = std::env::var_os(WORKER_LINKER_ENV);
        std::env::set_var(WORKER_LINKER_ENV, "C:/custom/ld.exe");
        let choice = choose_worker_linker();
        assert_eq!(choice.name(), "ld");
        assert_eq!(choice.label(), "ld (from the environment)");
        match previous {
            Some(value) => std::env::set_var(WORKER_LINKER_ENV, value),
            None => std::env::remove_var(WORKER_LINKER_ENV),
        }
    }

    #[cfg(all(windows, target_env = "gnu"))]
    #[test]
    fn the_probe_agrees_with_the_choice() {
        let probe = rust_lld_path();
        let choice = toolchain_worker_linker();
        match probe {
            Some(path) => {
                assert!(path.is_file(), "probe returned a missing file: {path:?}");
                assert!(path.ends_with("rust-lld.exe"));
                assert_eq!(choice.name(), "rust-lld");
            }
            None => assert_eq!(choice.name(), "system default"),
        }
    }
}
