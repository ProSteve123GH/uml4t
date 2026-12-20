//! Native `.deb` extraction: a Debian package is an `ar` archive whose
//! `data.tar.*` member holds the filesystem payload. The payload is streamed
//! through a decompressor into the tar extractor from `targz.rs`, so no host
//! `dpkg-deb` is needed.

use std::fs::File;
use std::io::{BufReader, ErrorKind, Read, Seek, SeekFrom};
use std::path::Path;

use crate::targz::tar_extract_stream_replace;

const AR_MAGIC: &[u8; 8] = b"!<arch>\n";
const AR_HEADER: usize = 60;

/// Parse one 60-byte ar member header into `(name, payload size)`. The fields
/// are ASCII, space padded: name[16] mtime[12] uid[6] gid[6] mode[8] size[10]
/// magic[2]. Sizes are decimal.
fn parse_ar_header(header: &[u8; AR_HEADER]) -> Result<(String, u64), String> {
    if &header[58..60] != b"`\n" {
        return Err("invalid ar member header".to_string());
    }
    let name = String::from_utf8_lossy(&header[..16]);
    let name = name.trim().trim_end_matches('/');
    let size = String::from_utf8_lossy(&header[48..58]);
    let size: u64 = size
        .trim()
        .parse()
        .map_err(|_| format!("invalid ar member size for {name:?}"))?;
    Ok((name.to_string(), size))
}

/// Extract the `data.tar.*` payload of `deb` into `dest`, preserving modes,
/// symlinks and hardlinks exactly like `targz::targz_extract`.
pub fn extract_deb(deb: &Path, dest: &Path) -> Result<(), String> {
    let mut file =
        File::open(deb).map_err(|e| format!("cannot open {}: {e}", deb.display()))?;
    let mut magic = [0u8; 8];
    file.read_exact(&mut magic)
        .map_err(|_| format!("not an ar archive: {}", deb.display()))?;
    if &magic != AR_MAGIC {
        return Err(format!("not an ar archive: {}", deb.display()));
    }
    loop {
        let mut header = [0u8; AR_HEADER];
        let mut got = 0;
        while got < AR_HEADER {
            match file.read(&mut header[got..]) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(format!("cannot read {}: {e}", deb.display())),
            }
        }
        if got == 0 {
            break;
        }
        if got < AR_HEADER {
            return Err(format!("truncated ar archive: {}", deb.display()));
        }
        let (name, size) = parse_ar_header(&header)?;
        if !name.starts_with("data.tar") {
            // Members are padded to even offsets.
            file.seek(SeekFrom::Current((size + size % 2) as i64))
                .map_err(|e| format!("cannot read {}: {e}", deb.display()))?;
            continue;
        }
        let member = (&mut file).take(size);
        match name.as_str() {
            "data.tar" => tar_extract_stream_replace(member, dest)?,
            "data.tar.gz" => tar_extract_stream_replace(flate2::read::GzDecoder::new(member), dest)?,
            "data.tar.zst" => {
                let dec = ruzstd::decoding::StreamingDecoder::new(BufReader::new(member))
                    .map_err(|e| {
                        format!("cannot decompress {name} in {}: {e}", deb.display())
                    })?;
                tar_extract_stream_replace(dec, dest)?;
            }
            "data.tar.xz" => {
                return Err(format!(
                    "{name} in {}: xz compression is not supported",
                    deb.display()
                ))
            }
            other => {
                return Err(format!(
                    "{other} in {}: unsupported compression",
                    deb.display()
                ))
            }
        }
        return Ok(());
    }
    Err(format!("missing data.tar member in {}", deb.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("uml4t-deb-{tag}-{}", std::process::id()));
        std::fs::remove_dir_all(&d).ok();
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Append one ar member (header + payload + even-offset padding).
    fn ar_member(out: &mut Vec<u8>, name: &str, data: &[u8]) {
        let header = format!(
            "{name:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
            0,
            0,
            0,
            "100644",
            data.len()
        );
        assert_eq!(header.len(), AR_HEADER);
        out.extend_from_slice(header.as_bytes());
        out.extend_from_slice(data);
        if data.len() % 2 == 1 {
            out.push(b'\n');
        }
    }

    fn write_deb(dir: &Path, members: &[(&str, &[u8])]) -> PathBuf {
        let mut bytes = AR_MAGIC.to_vec();
        for (name, data) in members {
            ar_member(&mut bytes, name, data);
        }
        let path = dir.join("test.deb");
        std::fs::write(&path, bytes).unwrap();
        path
    }

    /// Build a gzipped tar of a small tree with a nested file, a private
    /// directory, an executable and a symlink.
    fn data_tar_gz(dir: &Path) -> Vec<u8> {
        let src = dir.join("src");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(src.join("hello.txt"), b"hello deb").unwrap();
        std::fs::write(src.join("sub/run.sh"), b"#!/bin/sh\n").unwrap();
        std::os::unix::fs::symlink("hello.txt", src.join("link")).unwrap();
        std::fs::set_permissions(src.join("hello.txt"), PermissionsExt::from_mode(0o640))
            .unwrap();
        std::fs::set_permissions(src.join("sub/run.sh"), PermissionsExt::from_mode(0o755))
            .unwrap();
        std::fs::set_permissions(src.join("sub"), PermissionsExt::from_mode(0o700)).unwrap();
        let archive = dir.join("data.tar.gz");
        let st = std::process::Command::new("tar")
            .arg("czf")
            .arg(&archive)
            .arg("-C")
            .arg(&src)
            .arg(".")
            .status()
            .unwrap();
        assert!(st.success());
        std::fs::read(&archive).unwrap()
    }

    fn mode_of(p: &Path) -> u32 {
        std::fs::symlink_metadata(p)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777
    }

    #[test]
    fn extract_gz_deb_roundtrip() {
        let dir = tmpdir("gz");
        let data = data_tar_gz(&dir);
        // Odd-sized members before data.tar.gz must be skipped with padding.
        let deb = write_deb(
            &dir,
            &[
                ("debian-binary", b"2.0\n"),
                ("control.tar.gz", b"odd"),
                ("data.tar.gz", data.as_slice()),
            ],
        );
        let dest = dir.join("out");
        std::fs::create_dir_all(&dest).unwrap();
        extract_deb(&deb, &dest).unwrap();
        assert_eq!(std::fs::read(dest.join("hello.txt")).unwrap(), b"hello deb");
        assert_eq!(std::fs::read(dest.join("sub/run.sh")).unwrap(), b"#!/bin/sh\n");
        assert_eq!(mode_of(&dest.join("hello.txt")), 0o640);
        assert_eq!(mode_of(&dest.join("sub/run.sh")), 0o755);
        assert_eq!(mode_of(&dest.join("sub")), 0o700);
        assert_eq!(
            std::fs::read_link(dest.join("link")).unwrap(),
            Path::new("hello.txt")
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn extract_zst_deb_roundtrip() {
        let dir = tmpdir("zst");
        if crate::util::which("zstd").is_empty() {
            return;
        }
        let tar = dir.join("data.tar");
        let src = dir.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("z.txt"), b"zstd payload").unwrap();
        let st = std::process::Command::new("tar")
            .arg("cf")
            .arg(&tar)
            .arg("-C")
            .arg(&src)
            .arg(".")
            .status()
            .unwrap();
        assert!(st.success());
        let out = std::process::Command::new("zstd")
            .arg("-q")
            .arg("-c")
            .arg(&tar)
            .output()
            .unwrap();
        assert!(out.status.success());
        let deb = write_deb(
            &dir,
            &[
                ("debian-binary", b"2.0\n"),
                ("data.tar.zst", out.stdout.as_slice()),
            ],
        );
        let dest = dir.join("out");
        std::fs::create_dir_all(&dest).unwrap();
        extract_deb(&deb, &dest).unwrap();
        assert_eq!(std::fs::read(dest.join("z.txt")).unwrap(), b"zstd payload");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn ar_header_parsing_and_missing_data_member() {
        let mut header = [b' '; AR_HEADER];
        header[..4].copy_from_slice(b"odd ");
        header[48..53].copy_from_slice(b"12345");
        header[58..60].copy_from_slice(b"`\n");
        assert_eq!(parse_ar_header(&header).unwrap(), ("odd".to_string(), 12345));

        let mut bad = header;
        bad[58..60].copy_from_slice(b"xx");
        assert_eq!(
            parse_ar_header(&bad).unwrap_err(),
            "invalid ar member header"
        );

        let dir = tmpdir("missing");
        let deb = write_deb(
            &dir,
            &[("debian-binary", b"2.0\n"), ("control.tar.gz", b"ctl")],
        );
        let dest = dir.join("out");
        std::fs::create_dir_all(&dest).unwrap();
        let err = extract_deb(&deb, &dest).unwrap_err();
        assert!(err.starts_with("missing data.tar member in "), "{err}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn xz_payload_reports_unsupported() {
        let dir = tmpdir("xz");
        let deb = write_deb(&dir, &[("data.tar.xz", b"\xfd7zXZ\x00")]);
        let dest = dir.join("out");
        std::fs::create_dir_all(&dest).unwrap();
        let err = extract_deb(&deb, &dest).unwrap_err();
        assert!(err.contains("data.tar.xz"), "{err}");
        assert!(err.contains("xz compression is not supported"), "{err}");
        std::fs::remove_dir_all(&dir).ok();
    }
}
