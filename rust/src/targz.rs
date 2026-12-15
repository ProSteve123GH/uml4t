//! Native tar.gz reader. Faithful port of arm64/src/targz.cpp: the gzip header
//! is parsed by hand, the deflate stream is inflated, and the CRC32/ISIZE
//! trailer is verified exactly like the C++ implementation (which used miniz's
//! tinfl for the raw inflate step).
//!
//! Dependency path: `flate2` (rust_backend) fetched successfully on this
//! device, so raw DEFLATE comes from flate2::Decompress instead of a zlib FFI.

use std::fs::File;
use std::io::{BufReader, ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};

use crate::util::ensure_dir;

#[derive(Clone, Debug, Default)]
pub struct TarEntry {
    pub name: String,
    pub link: String,
    pub mode: u32,
    pub r#type: u8,
    pub size: u64,
}

fn crc32_update(mut crc: u32, data: &[u8]) -> u32 {
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb88320u32 & (crc & 1).wrapping_neg());
        }
    }
    crc
}

// ---- streaming gzip reader ------------------------------------------------

const IN_CHUNK: usize = 64 * 1024;

/// Streaming single-member gzip reader: compressed input is pulled from the
/// file in 64 KiB chunks and inflated straight into the caller's buffer, so
/// memory use is bounded regardless of the decompressed size. The CRC32 and
/// ISIZE trailer are verified against the bytes actually produced.
pub struct GzReader {
    file: File,
    path: PathBuf,
    decomp: Decompress,
    in_buf: [u8; IN_CHUNK],
    in_pos: usize,
    in_len: usize,
    eof: bool,
    crc: u32,
    total_out: u64,
    stream_end: bool,
    trailer_done: bool,
}

fn read_header_byte(
    file: &mut File,
    head: &[u8],
    pos: &mut usize,
) -> Result<u8, String> {
    if *pos < head.len() {
        let b = head[*pos];
        *pos += 1;
        return Ok(b);
    }
    let mut b = [0u8; 1];
    match file.read(&mut b) {
        Ok(1) => Ok(b[0]),
        _ => Err("truncated gzip header".to_string()),
    }
}

/// Parse the gzip header (magic already validated) and return the number of
/// header bytes consumed. `head` holds the first 18 file bytes.
fn parse_gzip_header(file: &mut File, head: &[u8]) -> Result<usize, String> {
    let flg = head[3];
    let mut pos: usize = 10;
    if flg & 4 != 0 {
        // FEXTRA
        let lo = read_header_byte(file, head, &mut pos)?;
        let hi = read_header_byte(file, head, &mut pos)?;
        let xlen = usize::from(lo) | (usize::from(hi) << 8);
        for _ in 0..xlen {
            read_header_byte(file, head, &mut pos)?;
        }
    }
    if flg & 8 != 0 {
        // FNAME
        while read_header_byte(file, head, &mut pos)? != 0 {}
    }
    if flg & 16 != 0 {
        // FCOMMENT
        while read_header_byte(file, head, &mut pos)? != 0 {}
    }
    if flg & 2 != 0 {
        // FHCRC
        read_header_byte(file, head, &mut pos)?;
        read_header_byte(file, head, &mut pos)?;
    }
    Ok(pos)
}

impl GzReader {
    pub fn open(path: &Path) -> Result<GzReader, String> {
        let mut file =
            File::open(path).map_err(|_| format!("cannot open {}", path.display()))?;
        // The C++ reader rejected anything shorter than a minimal gzip member
        // (10-byte header + 8-byte trailer) as "not a gzip file"; keep that.
        let mut head = [0u8; 18];
        let mut n = 0usize;
        while n < head.len() {
            match file.read(&mut head[n..]) {
                Ok(0) => break,
                Ok(k) => n += k,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(_) => return Err(format!("cannot open {}", path.display())),
            }
        }
        if n < 18 || head[0] != 0x1f || head[1] != 0x8b || head[2] != 8 {
            return Err(format!("not a gzip file: {}", path.display()));
        }
        let pos = parse_gzip_header(&mut file, &head[..n])?;
        let mut r = GzReader {
            file,
            path: path.to_path_buf(),
            decomp: Decompress::new(false), // raw deflate
            in_buf: [0u8; IN_CHUNK],
            in_pos: 0,
            in_len: 0,
            eof: false,
            crc: 0xffffffff,
            total_out: 0,
            stream_end: false,
            trailer_done: false,
        };
        // Bytes already read past the header are compressed payload.
        if pos < n {
            r.in_buf[..n - pos].copy_from_slice(&head[pos..n]);
            r.in_len = n - pos;
        }
        Ok(r)
    }

    fn refill(&mut self) -> Result<(), String> {
        if self.in_pos == self.in_len && !self.eof {
            match self.file.read(&mut self.in_buf) {
                Ok(0) => self.eof = true,
                Ok(n) => {
                    self.in_pos = 0;
                    self.in_len = n;
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(_) => return Err(format!("cannot open {}", self.path.display())),
            }
        }
        Ok(())
    }

    fn finish_trailer(&mut self) -> Result<(), String> {
        if self.trailer_done {
            return Ok(());
        }
        let mut t = [0u8; 8];
        for slot in &mut t {
            loop {
                if self.in_pos < self.in_len {
                    *slot = self.in_buf[self.in_pos];
                    self.in_pos += 1;
                    break;
                }
                if self.eof {
                    // A complete deflate stream without its 8-byte trailer.
                    return Err("gzip size mismatch".to_string());
                }
                match self.file.read(&mut self.in_buf) {
                    Ok(0) => self.eof = true,
                    Ok(n) => {
                        self.in_pos = 0;
                        self.in_len = n;
                    }
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    Err(_) => {
                        return Err(format!("cannot open {}", self.path.display()))
                    }
                }
            }
        }
        let want_crc = u32::from_le_bytes([t[0], t[1], t[2], t[3]]);
        let want_size = u32::from_le_bytes([t[4], t[5], t[6], t[7]]);
        // ISIZE is the output size modulo 2^32, so multi-GiB streams compare
        // correctly instead of skipping the check like the buffered reader.
        if want_size != self.total_out as u32 {
            return Err("gzip size mismatch".to_string());
        }
        if (self.crc ^ 0xffffffff) != want_crc {
            return Err("gzip CRC32 mismatch".to_string());
        }
        self.trailer_done = true;
        Ok(())
    }

    /// Bounded-memory read returning `Ok(0)` at the end of the gzip stream.
    fn read_stream(&mut self, out: &mut [u8]) -> Result<usize, String> {
        if out.is_empty() {
            return Ok(0);
        }
        loop {
            if self.trailer_done {
                return Ok(0);
            }
            if self.stream_end {
                self.finish_trailer()?;
                return Ok(0);
            }
            self.refill()?;
            let before_in = self.decomp.total_in();
            let before_out = self.decomp.total_out();
            let status = self
                .decomp
                .decompress(
                    &self.in_buf[self.in_pos..self.in_len],
                    out,
                    FlushDecompress::None,
                )
                .map_err(|_| "deflate decompression failed".to_string())?;
            let consumed = (self.decomp.total_in() - before_in) as usize;
            let produced = (self.decomp.total_out() - before_out) as usize;
            self.in_pos += consumed;
            if produced > 0 {
                self.crc = crc32_update(self.crc, &out[..produced]);
                self.total_out += produced as u64;
                return Ok(produced);
            }
            match status {
                Status::StreamEnd => self.stream_end = true,
                Status::Ok | Status::BufError => {
                    if self.in_pos == self.in_len && !self.eof {
                        continue; // refill next round
                    }
                    if consumed == 0 {
                        return Err("deflate decompression failed".to_string());
                    }
                }
            }
        }
    }
}

impl Read for GzReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.read_stream(buf).map_err(|e| {
            std::io::Error::new(ErrorKind::InvalidData, e)
        })
    }
}

/// Decompress a whole gzip file into memory. Only used by tests now: the hot
/// archive paths stream through [`GzReader`]. The 512 MiB cap keeps a mistaken
/// call from exhausting the device.
#[cfg(test)]
pub fn gunzip(path: &Path) -> Result<Vec<u8>, String> {
    const CAP: u64 = 512 * 1024 * 1024;
    let mut r = GzReader::open(path)?;
    let mut out: Vec<u8> = Vec::new();
    let mut chunk = [0u8; IN_CHUNK];
    loop {
        let n = r.read_stream(&mut chunk)?;
        if n == 0 {
            break;
        }
        if out.len() as u64 + n as u64 > CAP {
            return Err("gzip output too large".to_string());
        }
        out.extend_from_slice(&chunk[..n]);
    }
    Ok(out)
}

fn octal(p: &[u8], n: usize) -> u64 {
    let mut v: u64 = 0;
    for i in 0..n {
        let c = p[i];
        if !(b'0'..=b'7').contains(&c) {
            if c == b' ' || c == 0 {
                continue;
            }
            break;
        }
        v = v.wrapping_mul(8).wrapping_add(u64::from(c - b'0'));
    }
    v
}

fn field(p: &[u8], n: usize) -> String {
    let mut len = 0;
    while len < n && p[len] != 0 {
        len += 1;
    }
    String::from_utf8_lossy(&p[..len]).into_owned()
}

fn safe_name(name: &str) -> String {
    let name = name.trim_start_matches('/');
    let mut out = String::new();
    for part in name.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            continue;
        }
        if !out.is_empty() {
            out.push('/');
        }
        out.push_str(part);
    }
    out
}

/// Metadata records (PAX / GNU long names) larger than this are rejected:
/// they are only ever names or attribute strings.
const MAX_META: u64 = 1024 * 1024;

fn read_full<R: Read>(r: &mut R, buf: &mut [u8]) -> Result<usize, String> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(n)
}

fn skip_exact<R: Read>(r: &mut R, mut n: u64) -> Result<(), String> {
    let mut buf = [0u8; 64 * 1024];
    while n > 0 {
        let want = n.min(buf.len() as u64) as usize;
        let got = read_full(r, &mut buf[..want])?;
        if got < want {
            return Err("truncated tar entry".to_string());
        }
        n -= got as u64;
    }
    Ok(())
}

fn skip_pad<R: Read>(r: &mut R, size: u64) -> Result<(), String> {
    skip_exact(r, (512 - (size % 512)) % 512)
}

fn cstr(data: &[u8]) -> String {
    let end = data.iter().position(|&b| b == 0).unwrap_or(data.len());
    let mut s = String::from_utf8_lossy(&data[..end]).into_owned();
    if s.ends_with('\n') {
        s.pop();
    }
    while s.ends_with('\0') {
        s.pop();
    }
    s
}

/// Apply `path=` / `linkpath=` records from a PAX extended header payload.
fn parse_pax(data: &[u8], name: &mut String, link: &mut String) {
    let mut rest = data;
    while !rest.is_empty() {
        let mut i = 0;
        while i < rest.len() && rest[i].is_ascii_digit() {
            i += 1;
        }
        if i == 0 || i >= rest.len() || rest[i] != b' ' {
            break;
        }
        let len: usize = match std::str::from_utf8(&rest[..i])
            .ok()
            .and_then(|s| s.parse().ok())
        {
            Some(v) => v,
            None => break,
        };
        if len <= i + 1 || len > rest.len() {
            break;
        }
        let rec = &rest[i + 1..len];
        let rec = rec.strip_suffix(b"\n").unwrap_or(rec);
        if let Some(eq) = rec.iter().position(|&b| b == b'=') {
            let value = String::from_utf8_lossy(&rec[eq + 1..]).into_owned();
            match &rec[..eq] {
                b"path" => *name = value,
                b"linkpath" => *link = value,
                _ => {}
            }
        }
        rest = &rest[len..];
    }
}

/// Streaming ustar header scanner. Handles GNU long names (`L`/`K`) and PAX
/// extended headers (`x`, `g`) without buffering entry payloads.
struct TarScanner<R: Read> {
    r: R,
    next_name: String,
    next_link: String,
    pax_name: String,
    pax_link: String,
}

impl<R: Read> TarScanner<R> {
    fn new(r: R) -> TarScanner<R> {
        TarScanner {
            r,
            next_name: String::new(),
            next_link: String::new(),
            pax_name: String::new(),
            pax_link: String::new(),
        }
    }

    fn read_meta(&mut self, size: u64) -> Result<Vec<u8>, String> {
        if size > MAX_META {
            return Err("oversized pax header".to_string());
        }
        let mut data = vec![0u8; size as usize];
        let got = read_full(&mut self.r, &mut data)?;
        if got < data.len() {
            return Err("truncated tar entry".to_string());
        }
        skip_pad(&mut self.r, size)?;
        Ok(data)
    }

    /// Next real entry header, or `None` at the end of the archive.
    fn next(&mut self) -> Result<Option<TarEntry>, String> {
        loop {
            let mut h = [0u8; 512];
            let n = read_full(&mut self.r, &mut h)?;
            if n < 512 {
                return Ok(None);
            }
            if h.iter().all(|&b| b == 0) {
                return Ok(None);
            }
            if !field(&h[257..], 5).starts_with("ustar") {
                return Ok(None);
            }
            let stored = octal(&h[148..], 8);
            let mut sum: u64 = 0;
            for (i, &b) in h.iter().enumerate() {
                sum += u64::from(if (148..156).contains(&i) { 32 } else { b });
            }
            if stored != sum {
                return Err("tar header checksum mismatch".to_string());
            }
            let size = octal(&h[124..], 12);
            let r#type = h[156];
            if r#type == b'L' || r#type == b'K' || r#type == b'x' || r#type == b'g' {
                let data = self.read_meta(size)?;
                match r#type {
                    b'L' => self.next_name = cstr(&data),
                    b'K' => self.next_link = cstr(&data),
                    b'x' => parse_pax(&data, &mut self.pax_name, &mut self.pax_link),
                    _ => {}
                }
                continue;
            }
            let mut name = field(&h, 100);
            let prefix = field(&h[345..], 155);
            if !prefix.is_empty() {
                name = format!("{prefix}/{name}");
            }
            let name = if !self.pax_name.is_empty() {
                std::mem::take(&mut self.pax_name)
            } else if !self.next_name.is_empty() {
                std::mem::take(&mut self.next_name)
            } else {
                name
            };
            let link = if !self.pax_link.is_empty() {
                std::mem::take(&mut self.pax_link)
            } else if !self.next_link.is_empty() {
                std::mem::take(&mut self.next_link)
            } else {
                field(&h[157..], 100)
            };
            return Ok(Some(TarEntry {
                name,
                link,
                mode: octal(&h[100..], 8) as u32,
                r#type,
                size,
            }));
        }
    }

    fn skip_payload(&mut self, size: u64) -> Result<(), String> {
        skip_exact(&mut self.r, size)?;
        skip_pad(&mut self.r, size)
    }
}

pub fn targz_entries(path: &Path) -> Result<Vec<TarEntry>, String> {
    let gz = GzReader::open(path)?;
    let mut scanner = TarScanner::new(BufReader::with_capacity(64 * 1024, gz));
    let mut out = Vec::new();
    while let Some(e) = scanner.next()? {
        let size = e.size;
        out.push(e);
        scanner.skip_payload(size)?;
    }
    Ok(out)
}

/// Copy a regular-file payload to `target`, punching holes for all-zero
/// chunks so mostly-zero disk images stay sparse on disk.
fn extract_regular<R: Read>(r: &mut R, target: &Path, size: u64) -> Result<(), String> {
    let mut f = File::create(target).map_err(|_| format!("cannot write {}", target.display()))?;
    let mut buf = [0u8; 64 * 1024];
    let mut left = size;
    while left > 0 {
        let want = left.min(buf.len() as u64) as usize;
        let n = read_full(r, &mut buf[..want])?;
        if n < want {
            return Err("truncated tar entry".to_string());
        }
        if buf[..n].iter().all(|&b| b == 0) {
            f.seek(SeekFrom::Current(n as i64))
                .map_err(|_| format!("cannot write {}", target.display()))?;
        } else {
            f.write_all(&buf[..n])
                .map_err(|_| format!("cannot write {}", target.display()))?;
        }
        left -= n as u64;
    }
    // Materialize the declared length so trailing holes are correct.
    f.set_len(size)
        .map_err(|_| format!("cannot write {}", target.display()))?;
    Ok(())
}

/// Refuse to extract through an existing symlink: `create_dir_all` and
/// `File::create` would otherwise follow it out of the destination tree.
/// Absolute and `..` link *targets* stay allowed; only already-existing
/// symlink *path components* are rejected.
fn check_no_symlink_ancestors(root: &Path, target: &Path) -> Result<(), String> {
    let rel = match target.strip_prefix(root) {
        Ok(rel) => rel,
        Err(_) => return Ok(()),
    };
    let comps: Vec<_> = rel.components().collect();
    let mut cur = root.to_path_buf();
    for (i, comp) in comps.iter().enumerate() {
        cur.push(comp.as_os_str());
        if i + 1 == comps.len() {
            break; // the target itself is checked separately
        }
        if let Ok(meta) = std::fs::symlink_metadata(&cur) {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "refusing to extract through symlink {}",
                    cur.display()
                ));
            }
        }
    }
    Ok(())
}

/// Fail if the destination path itself already exists as a symlink.
fn check_target_not_symlink(target: &Path) -> Result<(), String> {
    if let Ok(meta) = std::fs::symlink_metadata(target) {
        if meta.file_type().is_symlink() {
            return Err(format!(
                "refusing to overwrite symlink {}",
                target.display()
            ));
        }
    }
    Ok(())
}

pub fn targz_extract(path: &Path, dest: &Path) -> Result<(), String> {
    let gz = GzReader::open(path)?;
    tar_extract_stream(gz, dest)
}

/// Extract a tar stream (from any reader) into `dest`. `targz_extract` feeds
/// it the gzip reader; `deb::extract_deb` feeds it a zstd/gzip decoder.
pub fn tar_extract_stream<R: Read>(reader: R, dest: &Path) -> Result<(), String> {
    tar_extract_stream_impl(reader, dest, false)
}

/// Like [`tar_extract_stream`], but an existing symlink at an entry's own
/// path is removed before the entry is written. This matches `dpkg-deb -x`
/// (Ubuntu's base image already ships e.g. `libsystemd.so.0` as a symlink
/// that the systemd `.deb` replaces); path *components* are still checked.
pub fn tar_extract_stream_replace<R: Read>(reader: R, dest: &Path) -> Result<(), String> {
    tar_extract_stream_impl(reader, dest, true)
}

fn tar_extract_stream_impl<R: Read>(
    reader: R,
    dest: &Path,
    replace_target_symlinks: bool,
) -> Result<(), String> {
    let mut scanner = TarScanner::new(BufReader::with_capacity(64 * 1024, reader));
    // Directory modes are applied only after every child has been written:
    // extracting *into* a 0555 or 0600 directory would otherwise fail, which
    // is why GNU tar also postpones them. Kept in archive order so the
    // reverse pass hits children before their parents.
    let mut dir_modes: Vec<(PathBuf, u32)> = Vec::new();
    while let Some(e) = scanner.next()? {
        let name = safe_name(&e.name);
        if name.is_empty() {
            scanner.skip_payload(e.size)?;
            continue;
        }
        let target = dest.join(&name);
        check_no_symlink_ancestors(dest, &target)?;
        if replace_target_symlinks {
            if let Ok(meta) = std::fs::symlink_metadata(&target) {
                if meta.file_type().is_symlink() {
                    let _ = std::fs::remove_file(&target);
                }
            }
        } else {
            check_target_not_symlink(&target)?;
        }
        if e.r#type == b'5' {
            ensure_dir(&target);
            dir_modes.push((target, e.mode & 0o7777));
            scanner.skip_payload(e.size)?;
            continue;
        }
        if let Some(parent) = target.parent() {
            ensure_dir(parent);
        }
        if e.r#type == b'2' {
            let _ = std::fs::remove_file(&target);
            // Preserve the target verbatim: the Ubuntu base relies on both
            // absolute (/usr/bin/mawk) and parent-relative (../usr/lib/...)
            // links that safe_name would mangle.
            let _ = std::os::unix::fs::symlink(&e.link, &target);
            scanner.skip_payload(e.size)?;
            continue;
        }
        if e.r#type == b'1' {
            let src = dest.join(safe_name(&e.link));
            let _ = std::fs::remove_file(&target);
            if std::fs::hard_link(&src, &target).is_err() {
                let _ = std::os::unix::fs::symlink(safe_name(&e.link), &target);
            }
            scanner.skip_payload(e.size)?;
            continue;
        }
        if e.r#type != b'0' && e.r#type != 0 {
            scanner.skip_payload(e.size)?;
            continue;
        }
        extract_regular(&mut scanner.r, &target, e.size)?;
        skip_pad(&mut scanner.r, e.size)?;
        std::fs::set_permissions(
            &target,
            std::os::unix::fs::PermissionsExt::from_mode(e.mode & 0o7777),
        )
        .map_err(|err| format!("cannot set mode on {}: {err}", target.display()))?;
    }
    // Deepest first: a parent may be read-only once its own mode lands.
    for (dir, mode) in dir_modes.into_iter().rev() {
        std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(mode))
            .map_err(|err| format!("cannot set mode on {}: {err}", dir.display()))?;
    }
    Ok(())
}

/// Split a name into ustar prefix/name fields, or None when it cannot fit.
fn split_name(name: &str) -> Option<(&str, &str)> {
    let bytes = name.as_bytes();
    if bytes.len() <= 100 {
        return Some(("", name));
    }
    let mut best = None;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'/' && i <= 155 && bytes.len() - i - 1 <= 100 {
            best = Some(i);
        }
    }
    best.map(|i| (&name[..i], &name[i + 1..]))
}

fn write_octal(field: &mut [u8], value: u64) {
    let width = field.len() - 1;
    let s = format!("{value:0width$o}");
    let bytes = s.as_bytes();
    let start = bytes.len().saturating_sub(width);
    field[..width].copy_from_slice(&bytes[start..]);
    field[width] = 0;
}

fn tar_header(name: &str, mode: u32, size: u64, mtime: u64) -> Result<[u8; 512], String> {
    let (prefix, base) = split_name(name).ok_or_else(|| format!("entry name too long: {name}"))?;
    let mut h = [0u8; 512];
    h[..base.len()].copy_from_slice(base.as_bytes());
    if !prefix.is_empty() {
        h[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
    }
    write_octal(&mut h[100..108], u64::from(mode & 0o7777));
    write_octal(&mut h[108..116], 0); // uid
    write_octal(&mut h[116..124], 0); // gid
    write_octal(&mut h[124..136], size);
    write_octal(&mut h[136..148], mtime);
    h[156] = b'0'; // regular file
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    for b in &mut h[148..156] {
        *b = b' ';
    }
    let sum: u64 = h.iter().map(|&b| u64::from(b)).sum();
    let s = format!("{sum:06o}\0 ");
    h[148..156].copy_from_slice(s.as_bytes());
    Ok(h)
}

/// Write a gzip-compressed ustar archive with the given (name, source path)
/// entries. File contents are streamed in 64 KiB chunks.
pub fn targz_write_gz(out: &Path, entries: &[(String, PathBuf)]) -> Result<(), String> {
    let mut file =
        File::create(out).map_err(|e| format!("cannot create {}: {e}", out.display()))?;
    // gzip header: magic, deflate, no flags, mtime 0, no extra flags, OS unknown.
    file.write_all(&[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 255])
        .map_err(|e| format!("cannot write archive: {e}"))?;
    let mut gz = GzWriter::new(file);
    for (name, path) in entries {
        let meta = std::fs::metadata(path)
            .map_err(|e| format!("cannot stat {}: {e}", path.display()))?;
        if !meta.is_file() {
            return Err(format!("not a regular file: {}", path.display()));
        }
        let size = meta.len();
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let mode = meta.permissions().mode() & 0o7777;
        gz.write_all(&tar_header(name, mode, size, mtime)?)?;
        let mut f =
            File::open(path).map_err(|e| format!("cannot open {}: {e}", path.display()))?;
        let mut buf = [0u8; 64 * 1024];
        let mut left = size;
        while left > 0 {
            let want = (left.min(buf.len() as u64)) as usize;
            let n = f
                .read(&mut buf[..want])
                .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
            if n == 0 {
                return Err(format!("short read: {}", path.display()));
            }
            gz.write_all(&buf[..n])?;
            left -= n as u64;
        }
        let pad = (512 - (size % 512) as usize) % 512;
        if pad > 0 {
            gz.write_all(&[0u8; 512][..pad])?;
        }
    }
    gz.write_all(&[0u8; 1024])?; // end-of-archive marker
    gz.finish()
}

// ---- tar.gz writer ---------------------------------------------------------

/// Streams raw DEFLATE into `out` while tracking the gzip CRC32/ISIZE.
struct GzWriter<W: Write> {
    out: W,
    comp: Compress,
    crc: u32,
    size: u32,
}

impl<W: Write> GzWriter<W> {
    fn new(out: W) -> GzWriter<W> {
        GzWriter {
            out,
            comp: Compress::new(Compression::default(), false),
            crc: 0xffffffff,
            size: 0,
        }
    }

    fn write_all(&mut self, data: &[u8]) -> Result<(), String> {
        self.crc = crc32_update(self.crc, data);
        self.size = self.size.wrapping_add(data.len() as u32);
        let mut consumed = 0usize;
        let mut out: Vec<u8> = Vec::with_capacity(64 * 1024);
        while consumed < data.len() {
            out.clear();
            if out.capacity() < 64 * 1024 {
                out.reserve(64 * 1024 - out.capacity());
            }
            let before_in = self.comp.total_in();
            self.comp
                .compress_vec(&data[consumed..], &mut out, FlushCompress::None)
                .map_err(|e| format!("deflate failed: {e}"))?;
            consumed += (self.comp.total_in() - before_in) as usize;
            self.out
                .write_all(&out)
                .map_err(|e| format!("cannot write archive: {e}"))?;
            if consumed < data.len() && out.is_empty() {
                return Err("deflate made no progress".to_string());
            }
        }
        Ok(())
    }

    fn finish(mut self) -> Result<(), String> {
        let mut out: Vec<u8> = Vec::with_capacity(64 * 1024);
        loop {
            out.clear();
            if out.capacity() < 64 * 1024 {
                out.reserve(64 * 1024 - out.capacity());
            }
            let before_out = self.comp.total_out();
            let status = self
                .comp
                .compress_vec(&[], &mut out, FlushCompress::Finish)
                .map_err(|e| format!("deflate finish failed: {e}"))?;
            self.out
                .write_all(&out)
                .map_err(|e| format!("cannot write archive: {e}"))?;
            if status == Status::StreamEnd {
                break;
            }
            if self.comp.total_out() == before_out && out.is_empty() {
                return Err("deflate finish made no progress".to_string());
            }
        }
        let crc = self.crc ^ 0xffffffff;
        self.out
            .write_all(&crc.to_le_bytes())
            .and_then(|_| self.out.write_all(&self.size.to_le_bytes()))
            .and_then(|_| self.out.flush())
            .map_err(|e| format!("cannot write archive: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("uml4t-targz-{tag}-{}", std::process::id()));
        std::fs::remove_dir_all(&d).ok();
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn make_fixture(dir: &Path) -> PathBuf {
        let src = dir.join("src");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(src.join("a.txt"), b"hello").unwrap();
        std::fs::write(src.join("sub/b.txt"), b"world").unwrap();
        std::os::unix::fs::symlink("a.txt", src.join("link.txt")).unwrap();
        let archive = dir.join("fixture.tar.gz");
        let st = std::process::Command::new("tar")
            .arg("czf")
            .arg(&archive)
            .arg("-C")
            .arg(&src)
            .arg(".")
            .status()
            .unwrap();
        assert!(st.success());
        archive
    }

    /// Large, highly compressible archive (> several 64 KiB output buffers)
    /// gzipped by the system `gzip`, to exercise multi-buffer inflate.
    fn make_large_fixture(dir: &Path) -> PathBuf {
        let src = dir.join("bigsrc");
        std::fs::create_dir_all(src.join("nested")).unwrap();
        std::fs::write(src.join("big.bin"), vec![b'A'; 700 * 1024]).unwrap();
        std::fs::write(src.join("nested/mixed.bin"), {
            let mut v = Vec::with_capacity(300 * 1024);
            for i in 0..300 * 1024 {
                v.push((i % 251) as u8);
            }
            v
        })
        .unwrap();
        std::fs::write(src.join("small.txt"), b"hello").unwrap();
        let tar = dir.join("big.tar");
        let st = std::process::Command::new("tar")
            .arg("cf")
            .arg(&tar)
            .arg("-C")
            .arg(&src)
            .arg(".")
            .status()
            .unwrap();
        assert!(st.success());
        let gz = dir.join("big.tar.gz");
        let out = File::create(&gz).unwrap();
        let st = std::process::Command::new("gzip")
            .arg("-c")
            .arg(&tar)
            .stdout(out)
            .status()
            .unwrap();
        assert!(st.success());
        gz
    }

    #[test]
    fn large_archive_roundtrip() {
        let dir = tmpdir("large");
        let archive = make_large_fixture(&dir);
        let raw = gunzip(&archive).unwrap();
        // Several 64 KiB output buffers' worth of decompressed tar.
        assert!(raw.len() > 700 * 1024, "raw len {}", raw.len());
        let entries = targz_entries(&archive).unwrap();
        let big = entries.iter().find(|e| e.name == "./big.bin").unwrap();
        assert_eq!(big.size, 700 * 1024);
        let small = entries.iter().find(|e| e.name == "./small.txt").unwrap();
        assert_eq!(small.size, 5);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn entries_and_extract() {
        let dir = tmpdir("extract");
        let archive = make_fixture(&dir);
        let entries = targz_entries(&archive).unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"./a.txt"), "names: {names:?}");
        assert!(names.contains(&"./sub/b.txt"), "names: {names:?}");
        assert!(names.contains(&"./link.txt"), "names: {names:?}");

        let dest = dir.join("out");
        std::fs::create_dir_all(&dest).unwrap();
        targz_extract(&archive, &dest).unwrap();
        assert_eq!(std::fs::read(dest.join("a.txt")).unwrap(), b"hello");
        assert_eq!(std::fs::read(dest.join("sub/b.txt")).unwrap(), b"world");
        let link = std::fs::read_link(dest.join("link.txt")).unwrap();
        assert_eq!(link, Path::new("a.txt"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn safe_paths() {
        assert_eq!(safe_name("/a/../../b/./c"), "a/b/c");
        assert_eq!(safe_name(".."), "");
        assert_eq!(safe_name(""), "");
        assert_eq!(safe_name("a//b"), "a/b");
    }

    /// One raw tar entry (header + payload + padding).
    fn tar_entry(name: &str, typ: u8, link: &str, data: &[u8]) -> Vec<u8> {
        let mut h = tar_header(name, 0o777, data.len() as u64, 0).unwrap();
        h[156] = typ;
        assert!(link.len() <= 100);
        h[157..157 + link.len()].copy_from_slice(link.as_bytes());
        for b in &mut h[148..156] {
            *b = b' ';
        }
        let sum: u64 = h.iter().map(|&b| u64::from(b)).sum();
        let s = format!("{sum:06o}\0 ");
        h[148..156].copy_from_slice(s.as_bytes());
        let mut out = h.to_vec();
        out.extend_from_slice(data);
        let pad = (512 - data.len() % 512) % 512;
        out.extend(std::iter::repeat(0).take(pad));
        out
    }

    fn gzip_bytes(dir: &Path, name: &str, data: &[u8]) -> PathBuf {
        let out = dir.join(name);
        let mut f = File::create(&out).unwrap();
        f.write_all(&[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 255]).unwrap();
        let mut gz = GzWriter::new(f);
        gz.write_all(data).unwrap();
        gz.finish().unwrap();
        out
    }

    /// `link -> <outside dir>` followed by `link/pwn` must not write through
    /// the symlink.
    #[test]
    fn extract_refuses_to_follow_symlink() {
        let dir = tmpdir("symlink-escape");
        let escape = dir.join("escape");
        std::fs::create_dir_all(&escape).unwrap();
        let mut tar = Vec::new();
        tar.extend(tar_entry("link", b'2', escape.to_str().unwrap(), b""));
        tar.extend(tar_entry("link/pwn", b'0', "", b"pwned"));
        tar.extend(vec![0u8; 1024]);
        let archive = gzip_bytes(&dir, "evil.tar.gz", &tar);
        let dest = dir.join("out");
        std::fs::create_dir_all(&dest).unwrap();

        let err = targz_extract(&archive, &dest).unwrap_err();
        assert!(err.contains("symlink"), "{err}");
        assert!(!escape.join("pwn").exists(), "escaped write happened");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Absolute link targets are still preserved: the base rootfs needs them.
    #[test]
    fn absolute_symlink_targets_are_preserved() {
        let dir = tmpdir("abs-link");
        let mut tar = Vec::new();
        tar.extend(tar_entry("abs", b'2', "/usr/bin/mawk", b""));
        tar.extend(vec![0u8; 1024]);
        let archive = gzip_bytes(&dir, "abs.tar.gz", &tar);
        let dest = dir.join("out");
        std::fs::create_dir_all(&dest).unwrap();
        targz_extract(&archive, &dest).unwrap();
        assert_eq!(
            std::fs::read_link(dest.join("abs")).unwrap(),
            Path::new("/usr/bin/mawk")
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    fn mode_of(p: &Path) -> u32 {
        std::fs::symlink_metadata(p)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777
    }

    /// Modes recorded in the archive must be applied to files and, after
    /// their children, to directories; symlinks must never be chmod'ed.
    #[test]
    fn extract_preserves_modes() {
        let dir = tmpdir("modes");
        let src = dir.join("src");
        std::fs::create_dir_all(src.join("private")).unwrap();
        std::fs::create_dir_all(src.join("sticky")).unwrap();
        std::fs::write(src.join("secret.txt"), b"secret").unwrap();
        std::fs::write(src.join("private/nested.txt"), b"nested").unwrap();
        std::fs::write(src.join("setuid.bin"), b"binary").unwrap();
        std::os::unix::fs::symlink("secret.txt", src.join("link")).unwrap();
        for (p, m) in [
            ("secret.txt", 0o640),
            ("private", 0o700),
            ("private/nested.txt", 0o600),
            ("sticky", 0o1777),
            ("setuid.bin", 0o4755),
        ] {
            std::fs::set_permissions(src.join(p), PermissionsExt::from_mode(m)).unwrap();
        }
        let archive = dir.join("modes.tar.gz");
        let st = std::process::Command::new("tar")
            .arg("czf")
            .arg(&archive)
            .arg("-C")
            .arg(&src)
            .arg(".")
            .status()
            .unwrap();
        assert!(st.success());

        let dest = dir.join("out");
        std::fs::create_dir_all(&dest).unwrap();
        targz_extract(&archive, &dest).unwrap();

        assert_eq!(mode_of(&dest.join("secret.txt")), 0o640);
        // The 0700 directory still received its nested file during extraction.
        assert_eq!(
            std::fs::read(dest.join("private/nested.txt")).unwrap(),
            b"nested"
        );
        assert_eq!(mode_of(&dest.join("private/nested.txt")), 0o600);
        assert_eq!(mode_of(&dest.join("private")), 0o700);
        assert_eq!(mode_of(&dest.join("sticky")), 0o1777);
        // Verified on this device: chmod keeps the setuid bit for the owner.
        assert_eq!(mode_of(&dest.join("setuid.bin")), 0o4755);
        // The symlink keeps its own mode and its target was not chmod'ed.
        let link = std::fs::symlink_metadata(dest.join("link")).unwrap();
        assert!(link.file_type().is_symlink());
        assert_eq!(link.permissions().mode() & 0o7777, 0o777);
        assert_eq!(mode_of(&dest.join("secret.txt")), 0o640);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `tar -tv` permission field (`-rwsr-xr-x`) to an octal mode.
    fn symbolic_mode(field: &str) -> u32 {
        let c: Vec<char> = field.chars().collect();
        assert_eq!(c.len(), 10, "bad mode field {field:?}");
        let mut m = 0u32;
        for (i, r, w, x, special) in [
            (1usize, 0o400u32, 0o200u32, 0o100u32, 0o4000u32),
            (4, 0o040, 0o020, 0o010, 0o2000),
            (7, 0o004, 0o002, 0o001, 0o1000),
        ] {
            if c[i] == 'r' {
                m |= r;
            }
            if c[i + 1] == 'w' {
                m |= w;
            }
            match c[i + 2] {
                'x' => m |= x,
                's' | 't' => m |= x | special,
                'S' | 'T' => m |= special,
                _ => {}
            }
        }
        m
    }

    /// Parity with the system tar on the real Ubuntu base: every mode the
    /// tarball records must come out of our extractor unchanged. The archive
    /// lives in the user's cache, so the test passes quietly when absent.
    #[test]
    fn ubuntu_base_modes_match_system_tar() {
        let Some(home) = std::env::var_os("HOME") else {
            return;
        };
        let archive = PathBuf::from(home)
            .join(".uml4t/cache/ubuntu-base-26.04.1-base-arm64.tar.gz");
        if !archive.exists() || crate::util::which("tar").is_empty() {
            return;
        }
        let out = std::process::Command::new("tar")
            .arg("-tvzf")
            .arg(&archive)
            .output()
            .unwrap();
        assert!(out.status.success());
        let mut want: std::collections::HashMap<String, u32> =
            std::collections::HashMap::new();
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let mut fields = line.split_whitespace();
            let Some(perm) = fields.next() else { continue };
            // perm owner/group size date time name...
            if let Some(name) = fields.nth(4) {
                want.insert(name.trim_end_matches('/').to_string(), symbolic_mode(perm));
            }
        }

        let dir = tmpdir("ubuntu-base-parity");
        let dest = dir.join("rootfs");
        std::fs::create_dir_all(&dest).unwrap();
        targz_extract(&archive, &dest).unwrap();

        // `bin` is a symlink to `usr/bin` in the merged-/usr base image.
        let checks = [
            ("etc/shadow", "etc/shadow"),
            ("etc/gshadow", "etc/gshadow"),
            ("etc/passwd", "etc/passwd"),
            ("tmp", "tmp"),
            ("root", "root"),
            ("bin/su", "usr/bin/su"),
            ("usr/sbin/unix_chkpwd", "usr/sbin/unix_chkpwd"),
        ];
        let mut bad = Vec::new();
        for (path, member) in checks {
            let got = std::fs::metadata(dest.join(path))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777;
            let exp = *want.get(member).unwrap_or_else(|| panic!("{member} not in tar listing"));
            eprintln!("{path:24} tarball {exp:04o}  extracted {got:04o}");
            if got != exp {
                bad.push((path, exp, got));
            }
        }
        assert!(bad.is_empty(), "mode mismatches: {bad:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rejects_oversized_pax_header() {
        let dir = tmpdir("bigpax");
        let mut tar = Vec::new();
        tar.extend(tar_entry("x", b'x', "", &vec![0u8; (MAX_META + 1) as usize]));
        tar.extend(vec![0u8; 1024]);
        let archive = gzip_bytes(&dir, "bigpax.tar.gz", &tar);
        assert_eq!(targz_entries(&archive).unwrap_err(), "oversized pax header");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rejects_non_gzip() {
        let dir = tmpdir("notgz");
        let p = dir.join("x.gz");
        std::fs::write(&p, b"short").unwrap();
        let err = gunzip(&p).unwrap_err();
        assert!(err.starts_with("not a gzip file: "), "{err}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rejects_crc_mismatch() {
        let dir = tmpdir("crc");
        let archive = make_fixture(&dir);
        let mut data = std::fs::read(&archive).unwrap();
        let n = data.len();
        data[n - 8] ^= 0xff; // corrupt CRC32, keep ISIZE intact
        let bad = dir.join("bad.tar.gz");
        let mut f = File::create(&bad).unwrap();
        f.write_all(&data).unwrap();
        drop(f);
        assert_eq!(gunzip(&bad).unwrap_err(), "gzip CRC32 mismatch");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rejects_truncated_deflate() {
        let dir = tmpdir("trunc");
        let archive = make_fixture(&dir);
        let data = std::fs::read(&archive).unwrap();
        let bad = dir.join("bad.tar.gz");
        // Keep a valid gzip header but cut most of the deflate stream.
        std::fs::write(&bad, &data[..20]).unwrap();
        assert_eq!(gunzip(&bad).unwrap_err(), "deflate decompression failed");
        std::fs::remove_dir_all(&dir).ok();
    }

    fn vm_hwm_kib() -> u64 {
        let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmHWM:") {
                return rest
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
            }
        }
        0
    }

    /// Extracting a mostly-zero 256 MiB disk image must stay within a small
    /// memory bound and leave a sparse file behind.
    #[test]
    fn sparse_extract_bounded_memory() {
        let dir = tmpdir("sparse");
        let src = dir.join("rootfs.ext4");
        let size: u64 = 256 * 1024 * 1024;
        {
            let mut f = File::create(&src).unwrap();
            f.set_len(size).unwrap();
            f.seek(SeekFrom::Start(size / 2)).unwrap();
            f.write_all(b"MARKER").unwrap();
        }
        let archive = dir.join("sparse.tar.gz");
        targz_write_gz(&archive, &[("rootfs.ext4".to_string(), src)]).unwrap();

        let dest = dir.join("out");
        std::fs::create_dir_all(&dest).unwrap();
        let before = vm_hwm_kib();
        // Listing must not retain the 256 MiB payload either.
        let entries = targz_entries(&archive).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].size, size);
        targz_extract(&archive, &dest).unwrap();
        let after = vm_hwm_kib();
        // Generous bound: streaming extraction uses well under 1 MiB of
        // buffers. Other tests may run in parallel in the same process, so
        // when the process high-water mark is already above the bound only
        // require that extraction did not grow it much.
        let limit = 64 * 1024; // KiB
        if before < limit {
            assert!(
                after < limit,
                "peak RSS {after} KiB (before {before} KiB) exceeds {limit} KiB"
            );
        } else {
            assert!(
                after <= before + 16 * 1024,
                "peak RSS grew from {before} KiB to {after} KiB"
            );
        }

        let out = dest.join("rootfs.ext4");
        let meta = std::fs::metadata(&out).unwrap();
        assert_eq!(meta.len(), size);
        use std::os::unix::fs::MetadataExt;
        assert!(
            meta.blocks() * 512 < size / 8,
            "not sparse: {} bytes on disk for {size} bytes",
            meta.blocks() * 512
        );
        let mut f = File::open(&out).unwrap();
        let mid = size / 2;
        for off in [0u64, 12345, mid - 4096, mid + 4096, size - 4096] {
            f.seek(SeekFrom::Start(off)).unwrap();
            let mut b = [1u8; 4096];
            f.read_exact(&mut b).unwrap();
            assert!(b.iter().all(|&x| x == 0), "nonzero byte at offset {off}");
        }
        f.seek(SeekFrom::Start(mid)).unwrap();
        let mut marker = [0u8; 6];
        f.read_exact(&mut marker).unwrap();
        assert_eq!(&marker, b"MARKER");
        std::fs::remove_dir_all(&dir).ok();
    }

    fn make_long_fixture(dir: &Path, format: &str) -> PathBuf {
        let src = dir.join(format!("src-{format}"));
        let sub = src.join("d".repeat(60)).join("e".repeat(60));
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("file.txt"), b"long").unwrap();
        let archive = dir.join(format!("{format}.tar.gz"));
        let st = std::process::Command::new("tar")
            .arg("czf")
            .arg(&archive)
            .arg(format!("--format={format}"))
            .arg("-C")
            .arg(&src)
            .arg(".")
            .status()
            .unwrap();
        assert!(st.success());
        archive
    }

    /// GNU `L` records and PAX `x` records both carry >100-char names.
    #[test]
    fn long_names_gnu_and_pax() {
        let dir = tmpdir("longnames");
        let deep = format!("./{}/{}", "d".repeat(60), "e".repeat(60));
        for format in ["gnu", "pax"] {
            let archive = make_long_fixture(&dir, format);
            let entries = targz_entries(&archive).unwrap();
            let file = match entries.iter().find(|e| e.name.ends_with("file.txt")) {
                Some(f) => f,
                None => panic!("{format}: no file.txt in {entries:?}"),
            };
            assert_eq!(file.name, format!("{deep}/file.txt"), "format {format}");
            let dest = dir.join(format!("out-{format}"));
            std::fs::create_dir_all(&dest).unwrap();
            targz_extract(&archive, &dest).unwrap();
            assert_eq!(
                std::fs::read(dest.join(&deep).join("file.txt")).unwrap(),
                b"long"
            );
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn write_roundtrip() {
        let dir = tmpdir("write");
        let src = dir.join("src");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(src.join("a.txt"), b"hello").unwrap();
        let big: Vec<u8> = (0..1200 * 1024).map(|i| (i % 251) as u8).collect();
        std::fs::write(src.join("big.bin"), &big).unwrap();
        std::fs::write(src.join("sub/b.txt"), b"world").unwrap();
        let archive = dir.join("out.tar.gz");
        let entries = vec![
            ("a.txt".to_string(), src.join("a.txt")),
            ("big.bin".to_string(), src.join("big.bin")),
            ("sub/b.txt".to_string(), src.join("sub/b.txt")),
        ];
        targz_write_gz(&archive, &entries).unwrap();

        // Our own reader lists the same names and sizes.
        let got = targz_entries(&archive).unwrap();
        let names: Vec<&str> = got.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["a.txt", "big.bin", "sub/b.txt"]);
        let big_entry = got.iter().find(|e| e.name == "big.bin").unwrap();
        assert_eq!(big_entry.size, big.len() as u64);

        // And extracts to identical contents.
        let dest = dir.join("out");
        std::fs::create_dir_all(&dest).unwrap();
        targz_extract(&archive, &dest).unwrap();
        assert_eq!(std::fs::read(dest.join("a.txt")).unwrap(), b"hello");
        assert_eq!(std::fs::read(dest.join("big.bin")).unwrap(), big);
        assert_eq!(std::fs::read(dest.join("sub/b.txt")).unwrap(), b"world");

        // The system tar agrees (skipped where tar is unavailable).
        if !crate::util::which("tar").is_empty() {
            let out = std::process::Command::new("tar")
                .arg("-tzf")
                .arg(&archive)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "tar: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let list = String::from_utf8_lossy(&out.stdout);
            for name in ["a.txt", "big.bin", "sub/b.txt"] {
                assert!(list.lines().any(|l| l == name), "tar list: {list}");
            }
        }
        std::fs::remove_dir_all(&dir).ok();
    }
}
