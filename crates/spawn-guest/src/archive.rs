use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};

const MAX_ENTRIES: u64 = 100_000;
const MAX_UNCOMPRESSED_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const ZSTD_LEVEL: i32 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    pub entries: u64,
    pub bytes: u64,
}

pub fn pack_tar_zst<W: Write>(source: &Path, writer: W) -> io::Result<()> {
    let meta = fs::symlink_metadata(source)?;
    let encoder = zstd::stream::write::Encoder::new(writer, ZSTD_LEVEL)?;
    let mut builder = tar::Builder::new(encoder);
    builder.follow_symlinks(false);
    if meta.is_dir() {
        builder.append_dir_all(".", source)?;
    } else if meta.is_file() {
        let name = source
            .file_name()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"))?;
        let mut file = File::open(source)?;
        builder.append_file(name, &mut file)?;
    } else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path must be a file or directory",
        ));
    }
    let encoder = builder.into_inner()?;
    let mut writer = encoder.finish()?;
    writer.flush()
}

pub fn unpack_tar_zst<R: Read>(reader: R, dest: &Path) -> io::Result<Summary> {
    fs::create_dir_all(dest)?;
    let canonical_dest = fs::canonicalize(dest)?;
    let decoder = zstd::stream::read::Decoder::new(reader)?;
    let mut archive = tar::Archive::new(decoder);
    let mut entries = 0u64;
    let mut bytes = 0u64;

    for item in archive.entries()? {
        let mut entry = item?;
        entries = entries.saturating_add(1);
        if entries > MAX_ENTRIES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("archive exceeds {MAX_ENTRIES} entries"),
            ));
        }

        let rel = entry.path()?.into_owned();
        let clean = sanitize_relative(&rel)?;
        let target = canonical_dest.join(&clean);
        let kind = entry.header().entry_type();

        match kind {
            tar::EntryType::Directory => {
                if !clean.as_os_str().is_empty() {
                    ensure_no_symlink_dirs(&canonical_dest, &clean)?;
                }
            }
            tar::EntryType::Regular | tar::EntryType::Continuous => {
                let size = entry.header().size()?;
                bytes = bytes.saturating_add(size);
                if bytes > MAX_UNCOMPRESSED_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "archive exceeds maximum uncompressed size",
                    ));
                }
                if let Some(parent_rel) = clean.parent() {
                    ensure_no_symlink_dirs(&canonical_dest, parent_rel)?;
                }
                if target.symlink_metadata().is_ok() {
                    let _ = fs::remove_file(&target);
                }
                let mut out = File::create(&target)?;
                io::copy(&mut entry, &mut out)?;
                #[cfg(unix)]
                if let Ok(mode) = entry.header().mode() {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(&target, fs::Permissions::from_mode(mode & 0o7777));
                }
            }
            tar::EntryType::Symlink => {
                let link = entry
                    .link_name()?
                    .ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidData, "missing symlink target")
                    })?
                    .into_owned();
                validate_link_target(&clean, &link)?;
                if let Some(parent_rel) = clean.parent() {
                    ensure_no_symlink_dirs(&canonical_dest, parent_rel)?;
                }
                if target.symlink_metadata().is_ok() {
                    let _ = fs::remove_file(&target);
                }
                #[cfg(unix)]
                std::os::unix::fs::symlink(&link, &target)?;
            }
            tar::EntryType::Link => {
                let link = entry
                    .link_name()?
                    .ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidData, "missing hardlink target")
                    })?
                    .into_owned();
                let clean_link = sanitize_relative(&link)?;
                let link_src = canonical_dest.join(&clean_link);
                let canon_src = fs::canonicalize(&link_src).map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("invalid hardlink source: {}", link.display()),
                    )
                })?;
                if !canon_src.starts_with(&canonical_dest) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("hardlink escapes destination: {}", link.display()),
                    ));
                }
                if let Some(parent_rel) = clean.parent() {
                    ensure_no_symlink_dirs(&canonical_dest, parent_rel)?;
                }
                if target.symlink_metadata().is_ok() {
                    let _ = fs::remove_file(&target);
                }
                fs::hard_link(&canon_src, &target)?;
            }
            tar::EntryType::GNULongName
            | tar::EntryType::GNULongLink
            | tar::EntryType::XHeader
            | tar::EntryType::XGlobalHeader => {}
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unsupported tar entry type: {kind:?}"),
                ));
            }
        }
    }

    Ok(Summary { entries, bytes })
}

fn ensure_no_symlink_dirs(canonical_dest: &Path, rel_dir: &Path) -> io::Result<()> {
    let mut cur = canonical_dest.to_path_buf();
    for component in rel_dir.components() {
        let Component::Normal(part) = component else {
            continue;
        };
        cur.push(part);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "archive path traverses non-directory or symlink: {}",
                            cur.display()
                        ),
                    ));
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&cur)?;
            }
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

fn sanitize_relative(path: &Path) -> io::Result<PathBuf> {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => out.push(part),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unsafe archive path: {}", path.display()),
                ));
            }
        }
    }
    Ok(out)
}

fn validate_link_target(entry_rel: &Path, link: &Path) -> io::Result<()> {
    if link.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("absolute symlink target not allowed: {}", link.display()),
        ));
    }
    let mut depth: isize = entry_rel
        .parent()
        .map_or(0, |p| p.components().count() as isize);
    for component in link.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(_) => depth += 1,
            Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("symlink escapes destination: {}", link.display()),
                    ));
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unsafe symlink target: {}", link.display()),
                ));
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub mod grpc {
    use std::fs::{self, File};
    use std::io::{self, Write};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use nix::unistd::{Gid, Uid, setfsgid, setfsuid};
    use spawn_proto::guest::v1::archive_write_chunk::Chunk as WritePart;
    use spawn_proto::guest::v1::{ArchiveChunk, ArchiveSummary, ArchiveWriteChunk};
    use tokio::io::AsyncWriteExt;
    use tokio::sync::mpsc;
    use tonic::{Status, Streaming};

    use super::{pack_tar_zst, unpack_tar_zst};
    use crate::files::{CHUNK, resolve, user};

    pub type ArchiveSender = mpsc::Sender<Result<ArchiveChunk, Status>>;

    struct ChannelWriter {
        tx: ArchiveSender,
        buf: Vec<u8>,
    }

    impl ChannelWriter {
        fn new(tx: ArchiveSender) -> Self {
            Self {
                tx,
                buf: Vec::with_capacity(CHUNK),
            }
        }

        fn send_buf(&mut self) -> io::Result<()> {
            if self.buf.is_empty() {
                return Ok(());
            }
            let data = std::mem::replace(&mut self.buf, Vec::with_capacity(CHUNK));
            self.tx
                .blocking_send(Ok(ArchiveChunk { data }))
                .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "archive stream closed"))
        }
    }

    impl Write for ChannelWriter {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.buf.extend_from_slice(data);
            if self.buf.len() >= CHUNK {
                self.send_buf()?;
            }
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.send_buf()
        }
    }

    struct FsIds;

    impl FsIds {
        fn switch(uid: Uid, gid: Gid) -> Self {
            setfsgid(gid);
            setfsuid(uid);
            Self
        }
    }

    impl Drop for FsIds {
        fn drop(&mut self) {
            setfsuid(Uid::from_raw(0));
            setfsgid(Gid::from_raw(0));
        }
    }

    pub async fn read(path: &str, user_name: &str, tx: ArchiveSender) {
        let (path, user) = match (resolve(path), user(user_name)) {
            (Ok(path), Ok(user)) => (path, user),
            (Err(status), _) | (_, Err(status)) => {
                let _ = tx.send(Err(status)).await;
                return;
            }
        };
        let tx_err = tx.clone();
        let result = tokio::task::spawn_blocking(move || {
            let _reset = FsIds::switch(user.uid, user.gid);
            let mut writer = ChannelWriter::new(tx);
            pack_tar_zst(&path, &mut writer)
        })
        .await;
        match result {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                let _ = tx_err
                    .send(Err(Status::failed_precondition(error.to_string())))
                    .await;
            }
            Err(error) => {
                let _ = tx_err
                    .send(Err(Status::internal(format!(
                        "archive task failed: {error}"
                    ))))
                    .await;
            }
        }
    }

    pub async fn write(mut stream: Streaming<ArchiveWriteChunk>) -> Result<ArchiveSummary, Status> {
        let header = match stream.message().await?.and_then(|c| c.chunk) {
            Some(WritePart::Header(header)) => header,
            _ => return Err(Status::invalid_argument("first message must be a header")),
        };
        let (dest, user) = (resolve(&header.path)?, user(&header.user)?);
        let temp_path = PathBuf::from(format!("/tmp/.spawn-archive-{}.tar.zst", unique()));
        struct TempGuard(PathBuf);
        impl Drop for TempGuard {
            fn drop(&mut self) {
                let _ = fs::remove_file(&self.0);
            }
        }
        let _temp_guard = TempGuard(temp_path.clone());
        let mut temp_file = tokio::fs::File::create(&temp_path)
            .await
            .map_err(|e| Status::internal(format!("create temp archive: {e}")))?;

        const MAX_COMPRESSED_BYTES: u64 = 1024 * 1024 * 1024;
        let mut received_bytes = 0u64;
        let mut committed = false;
        while let Some(chunk) = stream.message().await? {
            match chunk.chunk {
                Some(WritePart::Data(bytes)) => {
                    received_bytes = received_bytes.saturating_add(bytes.len() as u64);
                    if received_bytes > MAX_COMPRESSED_BYTES {
                        return Err(Status::resource_exhausted(
                            "compressed archive exceeds 1 GiB limit",
                        ));
                    }
                    temp_file.write_all(&bytes).await.map_err(|error| {
                        Status::internal(format!("write temp archive: {error}"))
                    })?;
                }
                Some(WritePart::Commit(true)) => {
                    committed = true;
                    break;
                }
                Some(WritePart::Commit(false)) => break,
                Some(WritePart::Header(_)) | None => {
                    return Err(Status::invalid_argument("unexpected archive chunk"));
                }
            }
        }
        drop(temp_file);
        if !committed {
            return Err(Status::cancelled("archive upload was not committed"));
        }

        let dest_display = dest.to_string_lossy().into_owned();
        let summary = tokio::task::spawn_blocking(move || {
            let file = File::open(&temp_path)?;
            let _reset = FsIds::switch(user.uid, user.gid);
            unpack_tar_zst(file, &dest)
        })
        .await;

        let summary = summary
            .map_err(|e| Status::internal(format!("unpack task failed: {e}")))?
            .map_err(|e| match e.kind() {
                io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput => {
                    Status::invalid_argument(e.to_string())
                }
                io::ErrorKind::PermissionDenied => Status::permission_denied(e.to_string()),
                io::ErrorKind::StorageFull => Status::resource_exhausted(e.to_string()),
                _ => Status::failed_precondition(e.to_string()),
            })?;

        Ok(ArchiveSummary {
            path: dest_display,
            entries: summary.entries,
            bytes: summary.bytes,
        })
    }

    fn unique() -> u64 {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        NEXT.fetch_add(1, Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("spawn-archive-test-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    #[test]
    fn round_trips_directory_tree() {
        let src = temp_dir("src");
        let dst = temp_dir("dst");
        fs::create_dir_all(src.join("nested")).expect("nested");
        fs::write(src.join("a.txt"), b"hello").expect("write a");
        fs::write(src.join("nested/b.txt"), b"world!").expect("write b");

        let mut buf = Vec::new();
        pack_tar_zst(&src, &mut buf).expect("pack");
        let summary = unpack_tar_zst(&buf[..], &dst).expect("unpack");

        assert!(summary.entries >= 3);
        assert_eq!(summary.bytes, 11);
        assert_eq!(fs::read(dst.join("a.txt")).expect("read a"), b"hello");
        assert_eq!(
            fs::read(dst.join("nested/b.txt")).expect("read b"),
            b"world!"
        );

        let _ = fs::remove_dir_all(&src);
        let _ = fs::remove_dir_all(&dst);
    }

    #[test]
    fn rejects_parent_traversal_entries() {
        let dst = temp_dir("traversal");
        let mut raw = Vec::new();
        {
            let enc = zstd::stream::write::Encoder::new(&mut raw, 1).expect("enc");
            let mut builder = tar::Builder::new(enc);
            let mut header = tar::Header::new_gnu();
            header.set_size(4);
            header.set_cksum();
            let path_bytes = b"../evil.txt";
            let raw_header = header.as_gnu_mut().expect("gnu");
            raw_header.name[..path_bytes.len()].copy_from_slice(path_bytes);
            header.set_cksum();
            builder.append(&header, &b"boom"[..]).expect("append");
            let enc = builder.into_inner().expect("inner");
            enc.finish().expect("finish");
        }
        let err = unpack_tar_zst(&raw[..], &dst).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let _ = fs::remove_dir_all(&dst);
    }

    #[test]
    fn rejects_escaping_symlinks() {
        assert!(validate_link_target(Path::new("a/b"), Path::new("../c")).is_ok());
        assert!(validate_link_target(Path::new("a/b"), Path::new("../../c")).is_err());
        assert!(validate_link_target(Path::new("a"), Path::new("/etc/passwd")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_chained_symlink_directory_traversal() {
        let dst = temp_dir("chained-symlink");
        let mut raw = Vec::new();
        {
            let enc = zstd::stream::write::Encoder::new(&mut raw, 1).expect("enc");
            let mut builder = tar::Builder::new(enc);

            let mut link_a = tar::Header::new_gnu();
            link_a.set_entry_type(tar::EntryType::Symlink);
            link_a.set_size(0);
            builder.append_link(&mut link_a, "a", ".").expect("link a");

            let mut link_b = tar::Header::new_gnu();
            link_b.set_entry_type(tar::EntryType::Symlink);
            link_b.set_size(0);
            builder
                .append_link(&mut link_b, "a/b", "..")
                .expect("link a/b");

            let mut file_hdr = tar::Header::new_gnu();
            file_hdr.set_size(4);
            file_hdr.set_mode(0o644);
            file_hdr.set_cksum();
            builder
                .append_data(&mut file_hdr, "a/b/escape.txt", &b"boom"[..])
                .expect("append file");

            let enc = builder.into_inner().expect("inner");
            enc.finish().expect("finish");
        }
        let err = unpack_tar_zst(&raw[..], &dst).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(!dst.parent().unwrap().join("escape.txt").exists());
        let _ = fs::remove_dir_all(&dst);
    }
}
