//! Files: reading, writing and hashing them with the path in every error, and
//! deterministic walks over the repository.

use std::fs;
use std::path::{Path, PathBuf};

/// The bytes of the file at `path`.
pub fn read(path: impl AsRef<Path>) -> Result<Vec<u8>, String> {
    let path = path.as_ref();
    fs::read(path).map_err(|e| format!("{}: {e}", path.display()))
}

/// The UTF-8 text of the file at `path`.
pub fn read_text(path: impl AsRef<Path>) -> Result<String, String> {
    let path = path.as_ref();
    fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))
}

/// Writes `data` to `path`, replacing the file.
pub fn write(path: impl AsRef<Path>, data: impl AsRef<[u8]>) -> Result<(), String> {
    let path = path.as_ref();
    fs::write(path, data).map_err(|e| format!("{}: {e}", path.display()))
}

/// Makes the directory `path` and every missing parent.
pub fn make_directory(path: impl AsRef<Path>) -> Result<(), String> {
    let path = path.as_ref();
    fs::create_dir_all(path).map_err(|e| format!("{}: {e}", path.display()))
}

/// An exclusive lock that releases the OS lock even after another process has
/// inherited an open file descriptor across a fork.
pub(crate) struct ExclusiveFile(pub(crate) fs::File);

impl ExclusiveFile {
    pub(crate) fn lock(file: fs::File) -> Result<Self, fs::TryLockError> {
        file.try_lock()?;
        Ok(Self(file))
    }
}

impl Drop for ExclusiveFile {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// A temporary sibling removed unless published at the destination.
pub(crate) struct PendingFile(PathBuf);

impl PendingFile {
    pub(crate) fn create(path: &Path) -> Result<(Self, fs::File), String> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let serial = NEXT.fetch_add(1, Ordering::Relaxed);
        let pending = path.with_file_name(format!(".{}.{}.partial", std::process::id(), serial));
        let file =
            fs::File::create_new(&pending).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok((Self(pending), file))
    }

    pub(crate) fn publish(self, path: &Path) -> Result<(), String> {
        fs::rename(&self.0, path).map_err(|e| format!("{}: {e}", path.display()))
    }
}

impl Drop for PendingFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Writes an authored fixture atomically when its bytes differ and returns their SHA-256.
pub fn write_if_changed(path: &Path, data: &[u8]) -> Result<String, String> {
    use std::io::Write;

    if fs::read(path).as_deref().ok() != Some(data) {
        let (pending, mut file) = PendingFile::create(path)?;
        file.write_all(data)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        drop(file);
        pending.publish(path)?;
    }
    Ok(crate::sha256::hex(data))
}

/// Whether `path` stays below the directory it is joined to: every component is a
/// plain name, none is a root, a prefix, `.` or `..`. The empty path has none.
pub fn plain(path: impl AsRef<Path>) -> bool {
    path.as_ref()
        .components()
        .all(|part| matches!(part, std::path::Component::Normal(_)))
}

/// Lowercase hexadecimal of `bytes`, two digits each.
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Decodes hexadecimal bytes in pairs.
pub fn unhex(text: &str) -> Result<Vec<u8>, String> {
    let (pairs, rest) = text.as_bytes().as_chunks::<2>();
    if !rest.is_empty() || !text.is_ascii() {
        return Err("expected pairs of hexadecimal digits".into());
    }
    pairs
        .iter()
        .enumerate()
        .map(|(offset, pair)| {
            let digits = std::str::from_utf8(pair).map_err(|error| error.to_string())?;
            u8::from_str_radix(digits, 16).map_err(|error| format!("{error}: {}", offset * 2))
        })
        .collect()
}

/// Decodes fixture bytes, with `~` for an empty input.
pub fn unhex_or_empty(text: &str) -> Result<Vec<u8>, String> {
    unhex(if text == "~" { "" } else { text })
}

/// The lower-case hex SHA-256 of the file at `path`, read in pieces.
pub fn sha256(path: &Path) -> Result<String, String> {
    crate::sha256::file_hex(path).map_err(|e| format!("{}: {e}", path.display()))
}

/// Regular files under `root` whose path relative to `root` passes `keep`, in
/// sorted order. Build output (`target`), symbolic links and hidden directories
/// other than `.github` are not entered.
pub fn walk(root: &Path, keep: &dyn Fn(&Path) -> bool) -> Vec<PathBuf> {
    let mut out = Vec::new();
    visit(root, root, keep, &mut out);
    out.sort();
    out
}

fn visit(root: &Path, dir: &Path, keep: &dyn Fn(&Path) -> bool, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if kind.is_dir() {
            if name == "target" || (name.starts_with('.') && name != ".github") {
                continue;
            }
            visit(root, &path, keep, out);
        } else if kind.is_file() && keep(path.strip_prefix(root).expect("walked under root")) {
            out.push(path);
        }
    }
}

/// Writes `text` to `path` as an executable script for a test to run, through a
/// child process, so that no descriptor of this process ever holds the file open for
/// writing. A process another thread spawns inherits every open descriptor until it
/// executes its program, and Linux refuses to execute a file some process holds open
/// for writing (`ETXTBSY`): a script this process wrote and closed can still be
/// refused while other tests spawn processes.
#[cfg(test)]
pub fn write_script(path: &Path, text: &str) {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut child = Command::new("sh")
        .args(["-c", "cat > \"$0\" && chmod 755 \"$0\""])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .expect("run sh");
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(text.as_bytes())
        .expect("write the script");
    let status = child.wait().expect("wait for sh");
    assert!(status.success(), "writing {}: {status}", path.display());
}

/// A fresh, empty scratch directory for tests.
#[cfg(test)]
pub fn scratch(name: &str) -> PathBuf {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "xtask-{name}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create scratch directory");
    dir
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_plain_path_has_only_names() {
        for path in ["a", "a/b.bin", ""] {
            assert!(super::plain(path), "{path}");
        }
        for path in ["/a", "../a", "a/../b", "./a", "a/.."] {
            assert!(!super::plain(path), "{path}");
        }
    }
}
