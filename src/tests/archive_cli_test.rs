//! #1306: the CLI archive path — MIME/extension classification, the unsafe
//! member guard, the magic sniff, and (where the host has the binary) a real
//! round trip plus the decompression-bomb ceiling.

use crate::utils::archive_cli::{
    ArchiveEntry, ArchiveKind, archive_kind, extract, is_safe_member_path, looks_like_tar,
    single_stream_name,
};

#[test]
fn archive_kind_from_mime() {
    assert_eq!(
        archive_kind("application/x-gtar-compressed", "sdd-factory.tgz"),
        Some(ArchiveKind::Gzip)
    );
    assert_eq!(
        archive_kind("application/gzip", "x.bin"),
        Some(ArchiveKind::Gzip)
    );
    assert_eq!(
        archive_kind("application/x-tar", "x.tar"),
        Some(ArchiveKind::Tar)
    );
    assert_eq!(
        archive_kind("application/x-xz", "x.tar.xz"),
        Some(ArchiveKind::Xz)
    );
    assert_eq!(
        archive_kind("application/zstd", "x.tar.zst"),
        Some(ArchiveKind::Zstd)
    );
    assert_eq!(
        archive_kind("application/x-bzip2", "x.tar.bz2"),
        Some(ArchiveKind::Bzip2)
    );
    assert_eq!(
        archive_kind("application/x-7z-compressed", "x.7z"),
        Some(ArchiveKind::SevenZip)
    );
    assert_eq!(
        archive_kind("application/vnd.rar", "x.rar"),
        Some(ArchiveKind::Rar)
    );
}

#[test]
fn archive_kind_falls_back_to_extension() {
    assert_eq!(
        archive_kind("application/octet-stream", "data.tar.gz"),
        Some(ArchiveKind::Gzip)
    );
    assert_eq!(
        archive_kind("application/octet-stream", "notes.txt.gz"),
        Some(ArchiveKind::Gzip)
    );
    assert_eq!(
        archive_kind("application/octet-stream", "bundle.tar.xz"),
        Some(ArchiveKind::Xz)
    );
    assert_eq!(
        archive_kind("application/octet-stream", "bundle.tar.zst"),
        Some(ArchiveKind::Zstd)
    );
    assert_eq!(archive_kind("", "plain.bin"), None);
}

#[test]
fn plain_zip_is_not_claimed_by_the_cli_module() {
    assert_eq!(archive_kind("application/zip", "a.zip"), None);
    assert_eq!(archive_kind("application/octet-stream", "a.zip"), None);
}

#[test]
fn unsafe_member_paths_are_rejected() {
    assert!(!is_safe_member_path("../evil"));
    assert!(!is_safe_member_path("/etc/passwd"));
    assert!(!is_safe_member_path("dir/../../evil"));
    assert!(!is_safe_member_path("~/x"));
    assert!(!is_safe_member_path("dir\\..\\evil"));
    assert!(is_safe_member_path("dir/notes.txt"));
    assert!(is_safe_member_path("a..b.txt"));
}

#[test]
fn stream_name_drops_the_compression_suffix() {
    assert_eq!(single_stream_name("notes.txt.gz"), "notes.txt");
    assert_eq!(single_stream_name("notes.TXT.GZ"), "notes.TXT");
    assert_eq!(single_stream_name("plain.zst"), "plain");
    assert_eq!(single_stream_name("noext"), "noext");
}

#[test]
fn tar_magic_needs_ustar_at_offset_257() {
    let mut buf = vec![0u8; 1024];
    buf[257..262].copy_from_slice(b"ustar");
    assert!(looks_like_tar(&buf));
    assert!(!looks_like_tar(b"not a tar"));
}

/// A gzip stream of highly compressible data far above the decompressed
/// ceiling must be refused as a bomb — the ceiling is enforced while streaming
/// and the child is killed when it is crossed. Skipped without `gzip`.
#[test]
fn decompression_bomb_is_refused_by_the_ceiling() {
    if crate::brain::provider::which_binary("gzip").is_none() {
        return;
    }
    use std::io::Write as _;

    // Spool 80 MiB of zeros to disk, then gzip THAT file to a second file, so
    // the test never depends on a pipe buffer to avoid a writer/reader
    // deadlock. `gzip -c` to a file keeps output off the 64 KiB pipe limit.
    let dir = tempfile::tempdir().expect("tempdir");
    let raw = dir.path().join("bomb.bin");
    {
        let mut f = std::fs::File::create(&raw).expect("create raw");
        let zeros = vec![0u8; 1024 * 1024];
        for _ in 0..80 {
            f.write_all(&zeros).expect("write zeros");
        }
    }
    let gz = std::process::Command::new("gzip")
        .arg("-c")
        .arg(&raw)
        .output()
        .expect("run gzip");
    assert!(gz.status.success(), "gzip must produce the bomb");

    let err = extract(ArchiveKind::Gzip, "bomb.gz", &gz.stdout)
        .expect_err("80 MiB decompressed must exceed the ceiling");
    assert!(
        err.contains("ceiling"),
        "expected a ceiling refusal, got: {err}"
    );
}

/// A real tar.gz round trip through the host `tar` + `gzip`: one text member
/// comes back under its name. Skipped when either binary is missing.
#[test]
fn tar_gz_round_trip_returns_the_member() {
    if crate::brain::provider::which_binary("gzip").is_none()
        || crate::brain::provider::which_binary("tar").is_none()
    {
        return;
    }

    // Build a tar in memory with the tar crate, then gzip it with the CLI.
    let payload: &[u8] = b"hello from inside the archive";
    let mut tar_buf = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut tar_buf);
        let mut header = tar::Header::new_gnu();
        header.set_size(payload.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, "notes.txt", payload)
            .expect("append tar member");
        builder.finish().expect("finish tar");
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let tar_path = dir.path().join("bundle.tar");
    std::fs::write(&tar_path, &tar_buf).expect("write tar");
    let gz = std::process::Command::new("gzip")
        .arg("-c")
        .arg(&tar_path)
        .output()
        .expect("run gzip");
    assert!(gz.status.success());

    let entries = extract(ArchiveKind::Gzip, "bundle.tar.gz", &gz.stdout)
        .expect("a valid small tar.gz must extract");
    let mut found = false;
    for entry in entries {
        if let ArchiveEntry::File { name, bytes } = entry
            && name == "notes.txt"
        {
            assert_eq!(bytes, payload);
            found = true;
        }
    }
    assert!(found, "the member must come back by name");
}
