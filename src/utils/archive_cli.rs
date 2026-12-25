//! CLI-backed archive extraction for inbound file classification (#1306).
//!
//! Deliberately NO new crate dependency: the hosts already ship `tar`, `gzip`,
//! `xz` and `zstd` (and `bzip2` on some), while `7z`/`rar` are absent on every
//! host — those stay classify-only, with a message that names the missing
//! binary. Every document is persisted BEFORE classification
//! (`telegram/inbound_media.rs`), so a file that cannot be unpacked is still
//! on disk and recoverable.
//!
//! Every extraction is bounded on purpose:
//! - a fresh temp directory under `~/.opencrabs/tmp/` (never the attachment
//!   store), removed on drop;
//! - a wall-clock timeout that kills the child's whole process group;
//! - a streamed decompressed-size ceiling (the child is killed the moment it
//!   is crossed) plus a per-file ceiling that mirrors the ZIP arm;
//! - a walk that keeps only REGULAR files: symlinks are skipped, and archive
//!   member names are rejected up front if they are absolute or carry `..`,
//!   so nothing can escape the temp directory. No `-P`/`--absolute-names` is
//!   ever passed.

use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Ceiling for a fully decompressed stream (50 MiB): a bomb is cut off while
/// streaming, not after it has filled the disk.
const DECOMPRESS_CEILING: usize = 50 * 1024 * 1024;
/// Per-file ceiling, matching the ZIP arm's `10 * 1024 * 1024`.
pub(crate) const ENTRY_SIZE_LIMIT: u64 = 10 * 1024 * 1024;
/// Wall-clock ceiling for one CLI child. Generous for a <=20 MB Telegram
/// document, and it guarantees a wedged child cannot hold the handler.
const CHILD_TIMEOUT: Duration = Duration::from_secs(30);
/// How much stderr we keep to quote in the log / note.
const STDERR_CEILING: usize = 4 * 1024;
/// Maximum bytes accepted from `tar -tf` (a name list is tiny).
const LIST_CEILING: usize = 256 * 1024;
/// Maximum number of files lifted out of one archive (mirrors the ZIP cap).
const MAX_FILES: usize = 50;

/// Archive family a document maps to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ArchiveKind {
    /// Plain `.tar`.
    Tar,
    /// `gzip` stream — a bare `.gz` or a gzipped tar (`.tgz`/`.tar.gz`).
    Gzip,
    /// `xz` stream — a bare `.xz` or a `.tar.xz`.
    Xz,
    /// `zstd` stream — a bare `.zst` or a `.tar.zst`.
    Zstd,
    /// `bzip2` stream — a bare `.bz2` or a `.tar.bz2` (binary probed).
    Bzip2,
    /// `.7z` — classify only (no host carries `7z`).
    SevenZip,
    /// `.rar` — classify only (no host carries `unrar`).
    Rar,
}

impl ArchiveKind {
    /// Label used in the notice injected into the prompt.
    pub(crate) fn label(self) -> &'static str {
        match self {
            ArchiveKind::Tar => "TAR",
            ArchiveKind::Gzip => "GZIP",
            ArchiveKind::Xz => "XZ",
            ArchiveKind::Zstd => "ZSTD",
            ArchiveKind::Bzip2 => "BZIP2",
            ArchiveKind::SevenZip => "7Z",
            ArchiveKind::Rar => "RAR",
        }
    }
}

/// One piece of `extract`'s answer, in archive order.
#[derive(Debug)]
pub(crate) enum ArchiveEntry {
    /// A regular file lifted out of the archive.
    File { name: String, bytes: Vec<u8> },
    /// Something skipped, worded as a note for the prompt.
    Note(String),
}

/// Classify a document as an archive family, or `None` when it is not one.
///
/// The MIME wins when it names a container; Telegram labels anything it does
/// not know `application/octet-stream`, so the extension is the fallback.
/// `zip` is deliberately absent: it has an in-code crate path in
/// `file_extract::extract_zip_contents`.
pub(crate) fn archive_kind(mime: &str, filename: &str) -> Option<ArchiveKind> {
    let lower = mime.trim().to_ascii_lowercase();
    if let Some(kind) = match lower.as_str() {
        "application/x-tar" | "application/tar" => Some(ArchiveKind::Tar),
        "application/gzip"
        | "application/x-gzip"
        | "application/x-gtar-compressed"
        | "application/x-compressed-tar"
        | "application/x-tgz" => Some(ArchiveKind::Gzip),
        "application/x-xz" | "application/x-xz-compressed-tar" => Some(ArchiveKind::Xz),
        "application/zstd" | "application/x-zstd" => Some(ArchiveKind::Zstd),
        "application/x-bzip2" | "application/x-bzip" | "application/x-bzip-compressed-tar" => {
            Some(ArchiveKind::Bzip2)
        }
        "application/x-7z-compressed" | "application/x-7z" => Some(ArchiveKind::SevenZip),
        "application/vnd.rar" | "application/x-rar" | "application/x-rar-compressed" => {
            Some(ArchiveKind::Rar)
        }
        _ => None,
    } {
        return Some(kind);
    }
    archive_kind_from_ext(filename)
}

/// Extension-only fallback for the octet-stream case.
fn archive_kind_from_ext(filename: &str) -> Option<ArchiveKind> {
    let base = filename
        .rsplit('/')
        .next()
        .unwrap_or(filename)
        .to_lowercase();
    let ext = base.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    match ext {
        "tar" => Some(ArchiveKind::Tar),
        "tgz" | "gz" | "gzip" => Some(ArchiveKind::Gzip),
        "xz" | "txz" => Some(ArchiveKind::Xz),
        "zst" | "tzst" => Some(ArchiveKind::Zstd),
        "bz2" | "tbz" | "tbz2" => Some(ArchiveKind::Bzip2),
        "7z" => Some(ArchiveKind::SevenZip),
        "rar" => Some(ArchiveKind::Rar),
        _ => None,
    }
}

/// True for any archive family we route away from plain classification —
/// used to refuse recursing into a nested archive.
pub(crate) fn is_archive_like(mime: &str, filename: &str) -> bool {
    archive_kind(mime, filename).is_some()
        || matches!(
            mime.trim().to_ascii_lowercase().as_str(),
            "application/zip" | "application/x-zip-compressed"
        )
}

/// Lift regular files out of `bytes` according to `kind`.
///
/// `Err(reason)` is a user-facing explanation (missing binary, timeout, bomb
/// ceiling, unsafe member path, a CLI that failed) that the caller wraps in
/// the `[<LABEL> archive: <name> — …]` notice.
pub(crate) fn extract(
    kind: ArchiveKind,
    filename: &str,
    bytes: &[u8],
) -> Result<Vec<ArchiveEntry>, String> {
    if let Some(reason) = classify_only_reason(kind) {
        return Err(reason);
    }

    let home_tmp = crate::config::opencrabs_home().join("tmp");
    fs::create_dir_all(&home_tmp).map_err(|e| format!("temp dir: {e}"))?;
    let work = tempfile::Builder::new()
        .prefix("oc-extract-")
        .tempdir_in(&home_tmp)
        .map_err(|e| format!("temp dir: {e}"))?;

    if kind == ArchiveKind::Tar {
        let tar_path = work.path().join("payload.tar");
        fs::write(&tar_path, bytes).map_err(|e| format!("write payload: {e}"))?;
        return extract_tar(&tar_path, work.path(), filename);
    }

    // A compressed stream: decompress under the streaming ceiling first, then
    // decide whether the content is a tar (`.tar.gz` labelled as `.gz`) or a
    // single file.
    let program = stream_program(kind)?;
    let payload = work.path().join("payload");
    fs::write(&payload, bytes).map_err(|e| format!("write payload: {e}"))?;
    let payload_str = payload
        .to_str()
        .ok_or_else(|| "temp payload path is not UTF-8".to_string())?;

    let decompressed = capture(
        program,
        &["-dc", payload_str],
        DECOMPRESS_CEILING,
        CHILD_TIMEOUT,
    )?;
    if decompressed.timed_out {
        return Err(format!(
            "`{program} -dc` timed out after {}s and was killed",
            CHILD_TIMEOUT.as_secs()
        ));
    }
    if decompressed.overflow {
        return Err(format!(
            "decompressed size exceeds the {} MiB ceiling — refused as a decompression bomb",
            DECOMPRESS_CEILING / 1024 / 1024
        ));
    }
    if !decompressed.success {
        let detail = first_line(&decompressed.stderr);
        return Err(format!("`{program} -dc` failed: {detail}"));
    }

    if looks_like_tar(&decompressed.stdout) {
        let tar_path = work.path().join("payload.tar");
        fs::write(&tar_path, &decompressed.stdout).map_err(|e| format!("write tar: {e}"))?;
        return extract_tar(&tar_path, work.path(), filename);
    }

    Ok(vec![ArchiveEntry::File {
        name: single_stream_name(filename),
        bytes: decompressed.stdout,
    }])
}

/// Why `kind` cannot be unpacked here, if it cannot.
fn classify_only_reason(kind: ArchiveKind) -> Option<String> {
    match kind {
        ArchiveKind::SevenZip => Some(
            "a 7z archive needs the `7z` binary, which is not installed on this host — \
             the file is saved; install p7zip (or re-send as .zip) to read it here"
                .to_string(),
        ),
        ArchiveKind::Rar => Some(
            "a rar archive needs the `unrar` binary, which is not installed on this host — \
             the file is saved; install unrar (or re-send as .zip) to read it here"
                .to_string(),
        ),
        ArchiveKind::Bzip2 => {
            if crate::brain::provider::which_binary("bzip2").is_some() {
                None
            } else {
                Some(
                    "a bzip2 archive needs the `bzip2` binary, which is not installed on \
                     this host — the file is saved; install bzip2 to read it here"
                        .to_string(),
                )
            }
        }
        _ => None,
    }
}

/// The decompressor for a compressed stream.
fn stream_program(kind: ArchiveKind) -> Result<&'static str, String> {
    match kind {
        ArchiveKind::Gzip => Ok("gzip"),
        ArchiveKind::Xz => Ok("xz"),
        ArchiveKind::Zstd => Ok("zstd"),
        ArchiveKind::Bzip2 => Ok("bzip2"),
        other => Err(format!("{} is not a compressed stream", other.label())),
    }
}

/// Extract an on-disk tar into a fresh subdirectory of `work` under the same
/// guards as the ZIP arm: unsafe member names refused up front, only regular
/// files read, per-file and total ceilings enforced.
fn extract_tar(tar_path: &Path, work: &Path, filename: &str) -> Result<Vec<ArchiveEntry>, String> {
    let tar_str = tar_path
        .to_str()
        .ok_or_else(|| "temp tar path is not UTF-8".to_string())?;

    // Refuse absolute members and `..` traversal before unpacking anything.
    // GNU tar would refuse these itself; a clear message beats a raw stderr.
    let listing = capture("tar", &["-tf", tar_str], LIST_CEILING, CHILD_TIMEOUT)?;
    if listing.timed_out {
        return Err(format!(
            "`tar -tf` timed out after {}s and was killed",
            CHILD_TIMEOUT.as_secs()
        ));
    }
    if listing.overflow {
        return Err(format!(
            "name listing exceeds the {} KiB ceiling — refused",
            LIST_CEILING / 1024
        ));
    }
    if !listing.success {
        let detail = first_line(&listing.stderr);
        return Err(format!("`tar -tf` failed: {detail}"));
    }
    for line in String::from_utf8_lossy(&listing.stdout).lines() {
        let name = line.trim();
        if !name.is_empty() && !is_safe_member_path(name) {
            return Err(format!(
                "refused unsafe member path `{name}` (absolute or `..`)"
            ));
        }
    }

    let out_dir = work.join("out");
    fs::create_dir_all(&out_dir).map_err(|e| format!("mkdir out: {e}"))?;
    let out_str = out_dir
        .to_str()
        .ok_or_else(|| "temp out path is not UTF-8".to_string())?;
    let unpacked = capture(
        "tar",
        &[
            "-xf",
            tar_str,
            "-C",
            out_str,
            "--no-same-owner",
            "--no-same-permissions",
        ],
        LIST_CEILING,
        CHILD_TIMEOUT,
    )?;
    if unpacked.timed_out {
        return Err(format!(
            "`tar -xf` timed out after {}s and was killed",
            CHILD_TIMEOUT.as_secs()
        ));
    }
    if !unpacked.success {
        let detail = first_line(&unpacked.stderr);
        return Err(format!("`tar -xf` failed: {detail}"));
    }

    let mut paths = Vec::new();
    walk_regular_files(&out_dir, &out_dir, &mut paths)?;

    let mut entries: Vec<ArchiveEntry> = Vec::new();
    let mut total: u64 = 0;
    let total_ceiling = ENTRY_SIZE_LIMIT * MAX_FILES as u64;
    let mut file_count = 0usize;
    let mut skipped_for_total = 0usize;

    for (i, (rel, path)) in paths.iter().enumerate() {
        if file_count >= MAX_FILES {
            let remaining = paths.len() - i;
            entries.push(ArchiveEntry::Note(format!(
                "[... and {remaining} more files truncated]"
            )));
            break;
        }
        let size = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        if size > ENTRY_SIZE_LIMIT {
            entries.push(ArchiveEntry::Note(format!(
                "[{rel} — skipped, too large ({}MB)]",
                size / 1024 / 1024
            )));
            continue;
        }
        if total + size > total_ceiling {
            skipped_for_total += 1;
            continue;
        }
        match fs::read(path) {
            Ok(bytes) => {
                total += bytes.len() as u64;
                file_count += 1;
                entries.push(ArchiveEntry::File {
                    name: rel.clone(),
                    bytes,
                });
            }
            Err(e) => entries.push(ArchiveEntry::Note(format!("[{rel} — read error: {e}]"))),
        }
    }
    if skipped_for_total > 0 {
        entries.push(ArchiveEntry::Note(format!(
            "[{skipped_for_total} file(s) skipped: archive exceeds the {} MiB total ceiling]",
            total_ceiling / 1024 / 1024
        )));
    }
    if entries.is_empty() {
        return Err(format!("no regular files found in {filename}"));
    }
    Ok(entries)
}

/// Whether an archive member name is safe to unpack into a temp directory:
/// not absolute, and with no `..` or `~` component. Enforced on the member
/// list before `tar` is handed the archive, so a hostile member never reaches
/// the filesystem.
pub(crate) fn is_safe_member_path(name: &str) -> bool {
    !(name.starts_with('/')
        || name
            .split(['/', '\\'])
            .any(|component| component == ".." || component == "~"))
}

/// Recursively collect `(relative path, absolute path)` for REGULAR files only.
/// Symlinks (and anything not a plain file) are skipped, never followed.
fn walk_regular_files(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<(), String> {
    let entries = fs::read_dir(dir).map_err(|e| format!("read_dir {}: {e}", dir.display()))?;
    for entry in entries.flatten() {
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.is_dir() {
            walk_regular_files(root, &path, out)?;
            continue;
        }
        if !meta.is_file() {
            // symlink, fifo, socket, device — never followed, never read
            continue;
        }
        let rel = match path.strip_prefix(root) {
            Ok(r) => r.to_string_lossy().replace('\\', "/"),
            Err(_) => continue,
        };
        let basename = rel.rsplit('/').next().unwrap_or(&rel);
        if basename.starts_with('.') || basename.starts_with("__MACOSX") {
            continue;
        }
        out.push((rel, path));
    }
    Ok(())
}

/// Drop the compression suffix from a bare stream's name (`notes.txt.gz` →
/// `notes.txt`), matching case-insensitively.
pub(crate) fn single_stream_name(filename: &str) -> String {
    let lower = filename.to_lowercase();
    for suffix in [".gzip", ".bz2", ".gz", ".xz", ".zst"] {
        if lower.ends_with(suffix) && filename.len() > suffix.len() {
            // `to_lowercase` can change byte length for some Unicode inputs, so
            // the cut point is validated rather than assumed to be a boundary.
            let cut = filename.len() - suffix.len();
            if filename.is_char_boundary(cut) {
                return filename[..cut].to_string();
            }
        }
    }
    filename.to_string()
}

/// True when the magic at offset 257 marks a POSIX/GNU tar.
pub(crate) fn looks_like_tar(bytes: &[u8]) -> bool {
    bytes.len() >= 512 && &bytes[257..262] == b"ustar"
}

fn first_line(stderr: &str) -> String {
    let line = stderr.lines().map(str::trim).find(|l| !l.is_empty());
    match line {
        Some(l) => crate::utils::truncate_str(l, 200).to_string(),
        None => "no stderr output".to_string(),
    }
}

/// What one bounded CLI child produced.
pub(crate) struct Capture {
    pub(crate) success: bool,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: String,
    /// The stdout ceiling was crossed and the child was killed.
    pub(crate) overflow: bool,
    /// The wall-clock ceiling was crossed and the child was killed.
    pub(crate) timed_out: bool,
}

/// Run `program` with `args` under a wall-clock timeout and a stdout ceiling.
///
/// The child gets its own process group on unix so the kill reaches any
/// decompressor grandchild; both pipes are drained by reader threads so a
/// child cannot block on a full pipe while we poll for exit.
pub(crate) fn capture(
    program: &str,
    args: &[&str],
    stdout_ceiling: usize,
    timeout: Duration,
) -> Result<Capture, String> {
    let mut cmd = std::process::Command::new(program);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn().map_err(|e| format!("{program}: {e}"))?;
    let pid = child.id();

    let overflow = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&overflow);
    let mut child_stdout = child
        .stdout
        .take()
        .ok_or_else(|| format!("{program}: stdout pipe missing"))?;
    let stdout_handle = std::thread::spawn(move || -> Vec<u8> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            match child_stdout.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if buf.len() + n > stdout_ceiling {
                        flag.store(true, Ordering::SeqCst);
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                Err(_) => break,
            }
        }
        buf
    });

    let mut child_stderr = child
        .stderr
        .take()
        .ok_or_else(|| format!("{program}: stderr pipe missing"))?;
    let stderr_handle = std::thread::spawn(move || -> String {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match child_stderr.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if buf.len() < STDERR_CEILING {
                        let room = STDERR_CEILING - buf.len();
                        buf.extend_from_slice(&chunk[..n.min(room)]);
                    }
                }
                Err(_) => break,
            }
        }
        String::from_utf8_lossy(&buf).trim().to_string()
    });

    let start = Instant::now();
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {}
            Err(_) => break None,
        }
        if overflow.load(Ordering::SeqCst) {
            kill_child_group(&mut child, pid);
            break child.wait().ok();
        }
        if start.elapsed() >= timeout {
            timed_out = true;
            kill_child_group(&mut child, pid);
            break child.wait().ok();
        }
        std::thread::sleep(Duration::from_millis(20));
    };

    let stdout = stdout_handle.join().unwrap_or_default();
    let stderr = stderr_handle.join().unwrap_or_default();
    Ok(Capture {
        success: status.is_some_and(|s| s.success()),
        stdout,
        stderr,
        overflow: overflow.load(Ordering::SeqCst),
        timed_out,
    })
}

/// Kill the child's process group (unix) so a decompressor's grandchildren
/// die with it, then reap the child.
fn kill_child_group(child: &mut std::process::Child, pid: u32) {
    #[cfg(unix)]
    {
        // SAFETY: `kill(2)` with a negative pid signals the process group the
        // child created via `process_group(0)`; it grants nothing a plain
        // `child.kill()` would not, only reaches the whole group. A pid that
        // has already exited fails harmlessly with ESRCH, which we ignore.
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
    }
    let _ = child.kill();
}
