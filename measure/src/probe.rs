//! Platform memory, mapped-image and staged-library probes.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
#[cfg(any(windows, target_os = "macos"))]
use std::process::Command;

#[cfg(windows)]
pub(crate) fn rss_bytes(pid: u32) -> Option<u64> {
    let script = format!("[Console]::Out.Write((Get-Process -Id {pid}).WorkingSet64)");
    let output = Command::new("powershell.exe")
        .args(["-NoProfile", "-Command", &script])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout).trim().parse().ok()
}

#[cfg(target_os = "linux")]
pub(crate) fn rss_bytes(pid: u32) -> Option<u64> {
    let text = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let line = text.lines().find(|line| line.starts_with("VmRSS:"))?;
    let kilobytes: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kilobytes * 1024)
}

#[cfg(target_os = "macos")]
pub(crate) fn rss_bytes(pid: u32) -> Option<u64> {
    let output = Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    let kilobytes: u64 = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .ok()?;
    Some(kilobytes * 1024)
}

/// The staged filename inside a platform line, after `target/hot`.
///
/// Lines from `/proc/maps`, `vmmap`, `lsof` and the Windows module list all
/// carry the path in a different place; taking the segment after the directory
/// gives a filename that survives truncation, escaped spaces and a trailing
/// ` (deleted)` marker. Counting filenames instead of regions is what makes a
/// leak visible: two generations are two different names.
fn staged_image_name<'a>(line: &'a str, needle: &str) -> Option<&'a str> {
    let index = line.find(needle)?;
    let rest = line[index + needle.len()..].trim_start_matches(|ch| ch == '/' || ch == '\\');
    let end = rest
        .find(|ch: char| ch.is_whitespace())
        .unwrap_or(rest.len());
    let name = &rest[..end];
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

fn images_from_lines<'a>(lines: impl IntoIterator<Item = &'a str>, needle: &str) -> Vec<String> {
    let mut images = BTreeSet::new();
    for line in lines {
        if let Some(name) = staged_image_name(line, needle) {
            images.insert(name.to_string());
        }
    }
    images.into_iter().collect()
}

#[cfg(windows)]
pub(crate) fn mapped_staged(root: &Path, pid: u32) -> Option<Vec<String>> {
    // The module list is the Windows equivalent of /proc/<pid>/maps: a
    // generation that FreeLibrary really unloaded is gone from it.
    // PowerShell compares against the native (backslash) path; parsing uses
    // the normalized one. Mixing them silently matches nothing.
    let native = root
        .join("target")
        .join("hot")
        .to_string_lossy()
        .into_owned();
    let needle = native.replace('\\', "/");
    let script = format!(
        "$p = Get-Process -Id {pid}; $p.Modules | Where-Object {{ $_.FileName -like '*{native}*' }} | ForEach-Object {{ $_.FileName }}"
    );
    let output = Command::new("powershell.exe")
        .args(["-NoProfile", "-Command", &script])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).replace('\\', "/");
    Some(images_from_lines(text.lines(), &needle))
}

#[cfg(target_os = "linux")]
pub(crate) fn mapped_staged(root: &Path, pid: u32) -> Option<Vec<String>> {
    let needle = root.join("target/hot").to_string_lossy().replace('\\', "/");
    let maps = fs::read_to_string(format!("/proc/{pid}/maps")).ok()?;
    // One loaded .so has several VMAs (r--p, r-xp, r--p, rw-p), and the
    // pathname is followed by ` (deleted)` once its staged file is gone.
    // Counting the filename dedupes the regions and keeps the leak visible.
    Some(images_from_lines(maps.lines(), &needle))
}

#[cfg(target_os = "macos")]
pub(crate) fn mapped_staged(root: &Path, pid: u32) -> Option<Vec<String>> {
    let needle = root.join("target/hot").to_string_lossy().into_owned();
    let mut names = BTreeSet::new();
    // `vmmap` still names an image whose staged file was unlinked, which
    // `lsof` may not; `lsof` covers what vmmap omits. Use both, by filename.
    if let Ok(output) = Command::new("vmmap").arg(pid.to_string()).output() {
        if output.status.success() {
            let text = String::from_utf8_lossy(&output.stdout);
            for name in images_from_lines(text.lines(), &needle) {
                names.insert(name);
            }
        }
    }
    if let Ok(output) = Command::new("lsof")
        .args(["-p", &pid.to_string(), "-Fn"])
        .output()
    {
        if output.status.success() {
            let text = String::from_utf8_lossy(&output.stdout);
            for line in text.lines().filter(|line| line.starts_with('n')) {
                let path = line.trim_start_matches('n');
                for name in images_from_lines(std::iter::once(path), &needle) {
                    names.insert(name);
                }
            }
        }
    }
    if names.is_empty() {
        None
    } else {
        Some(names.into_iter().collect())
    }
}

pub(crate) struct Staged {
    pub(crate) names: Vec<String>,
    pub(crate) bytes: u64,
}

pub(crate) fn staged(root: &Path) -> Staged {
    let mut names = Vec::new();
    let mut bytes = 0;
    if let Ok(entries) = fs::read_dir(root.join("target/hot")) {
        for entry in entries.flatten() {
            if let Ok(metadata) = entry.metadata() {
                if metadata.is_file() {
                    names.push(entry.file_name().to_string_lossy().into_owned());
                    bytes += metadata.len();
                }
            }
        }
    }
    Staged { names, bytes }
}

pub(crate) fn clean_staging(root: &Path) -> Result<(), String> {
    let directory = root.join("target/hot");
    let Ok(entries) = fs::read_dir(&directory) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !entry
            .metadata()
            .map(|metadata| metadata.is_file())
            .unwrap_or(false)
        {
            continue;
        }
        fs::remove_file(&path).map_err(|error| {
            format!(
                "cannot clear {} ({error}); another hotspike host is still running. Stop it before measuring.",
                path.display()
            )
        })?;
    }
    Ok(())
}
