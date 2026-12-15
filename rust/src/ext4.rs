//! Native ext2/ext4-compatible image writer.
//!
//! Replaces `mke2fs -d` for the rootfs and data disks: the image is built in
//! pure Rust from a host directory. The on-disk format is the classic ext2
//! inode/block layout with the `filetype` feature, which the kernel's ext4
//! driver mounts as ext4-without-journal (no extents, no journal, no
//! metadata_csum, no 64bit).
//!
//! Layout (4 KiB blocks, fixed geometry so images are reproducible):
//! - block 0: boot area + superblock at byte 1024
//! - block 1: group descriptor table (32-byte ext2 descriptors)
//! - per group: superblock+GDT copies with 32 reserved GDT blocks (mapped by
//!   the resize inode, see `write_resize_inode`), block bitmap, inode bitmap,
//!   inode table (8192 inodes of 128 B)
//! - `sparse_super`: superblock + GDT backups in groups that are powers of
//!   3, 5 or 7 (written exactly like `mke2fs -O sparse_super` does).
//!
//! The file is created sparse (`set_len`) and only metadata, inode tables and
//! non-zero data blocks are written, so a multi-GiB image does not cost
//! multi-GiB of disk or RAM.

use std::collections::{HashMap, HashSet};
use std::fs::{File, Metadata, OpenOptions};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::Path;

use crate::sha256;

const BLOCK_SIZE: u64 = 4096;
const BLOCKS_PER_GROUP: u32 = 32768;
const INODES_PER_GROUP: u32 = BLOCKS_PER_GROUP / 4;
const INODE_SIZE: u32 = 128;
const INODE_TABLE_BLOCKS: u32 = INODES_PER_GROUP * INODE_SIZE / BLOCK_SIZE as u32;
const FIRST_INO: u32 = 11;
const ROOT_INO: u32 = 2;
const RESERVED_INODES: u32 = FIRST_INO - 1;
const NDIR_BLOCKS: u64 = 12;
const PTRS: u64 = BLOCK_SIZE / 4;
const GD_SIZE: u32 = 32;
/// Free blocks kept after every superblock/GDT copy so the descriptor table
/// can grow later without relocating bitmaps or inode tables. `resize2fs`
/// would need `resize_inode` for this; `grow_image` finds the area by looking
/// at where the block bitmap starts.
const RESERVED_GDT_BLOCKS: u32 = 32;

const INCOMPAT_FILETYPE: u32 = 0x2;
const COMPAT_RESIZE_INODE: u32 = 0x10;
const RO_COMPAT_SPARSE_SUPER: u32 = 0x1;
const RO_COMPAT_LARGE_FILE: u32 = 0x2;
const RO_COMPAT_HUGE_FILE: u32 = 0x8;

const EXT2_VALID_FS: u16 = 0x1;
const S_IFMT: u16 = 0o170000;
const INCOMPAT_64BIT: u32 = 0x80;
const INCOMPAT_RECOVER: u32 = 0x4;

const S_IFREG: u16 = 0o100000;
const S_IFDIR: u16 = 0o040000;
const S_IFLNK: u16 = 0o120000;

const RO_COMPAT_METADATA_CSUM: u32 = 0x400;

const FT_REG: u8 = 1;
const FT_DIR: u8 = 2;
const FT_LNK: u8 = 7;

fn put_u16(buf: &mut [u8], off: usize, v: u16) {
    buf[off..off + 2].copy_from_slice(&v.to_le_bytes());
}

fn put_u32(buf: &mut [u8], off: usize, v: u32) {
    buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

fn is_power_of(mut n: u32, base: u32) -> bool {
    if n < 1 {
        return false;
    }
    while n % base == 0 {
        n /= base;
    }
    n == 1
}

/// Groups that carry a superblock+GDT backup with `sparse_super`.
fn has_super(group: u32) -> bool {
    group <= 1 || is_power_of(group, 3) || is_power_of(group, 5) || is_power_of(group, 7)
}

/// Backup groups in the order e2fsprogs' resize inode lists them
/// (1, 3, 5, 7, 9, 25, 27, 49, ...).
fn backup_groups(groups: u32) -> Vec<u32> {
    (1..groups).filter(|g| has_super(*g)).collect()
}

fn source_mtime(meta: &Metadata) -> u32 {
    let t = meta.mtime();
    if t < 0 {
        0
    } else if t > u32::MAX as i64 {
        u32::MAX
    } else {
        t as u32
    }
}

/// 128-byte ext2 inode (no extents, no extra fields).
#[derive(Clone, Copy, Default)]
struct Inode {
    mode: u16,
    size: u64,
    time: u32,
    links: u16,
    /// Allocated blocks in 512-byte sectors (`i_blocks`).
    sectors: u32,
    /// Extended attribute block (`i_file_acl`).
    file_acl: u32,
    block: [u32; 15],
}

impl Inode {
    fn encode(&self) -> [u8; INODE_SIZE as usize] {
        let mut b = [0u8; INODE_SIZE as usize];
        put_u16(&mut b, 0, self.mode);
        // i_uid = 0 (root), matching mke2fs -E root_owner=0:0
        put_u32(&mut b, 4, self.size as u32);
        put_u32(&mut b, 8, self.time); // atime
        put_u32(&mut b, 12, self.time); // ctime
        put_u32(&mut b, 16, self.time); // mtime
        // i_dtime = 0, i_gid = 0
        put_u16(&mut b, 26, self.links);
        put_u32(&mut b, 28, self.sectors);
        // i_flags, i_osd1 = 0
        for (i, p) in self.block.iter().enumerate() {
            put_u32(&mut b, 40 + i * 4, *p);
        }
        put_u32(&mut b, 104, self.file_acl);
        // i_dir_acl carries the high 32 bits of a large file's size.
        put_u32(&mut b, 108, (self.size >> 32) as u32);
        b
    }
}

/// Pointer block buffered in memory until it is complete.
struct Indirect {
    block: u32,
    data: [u8; BLOCK_SIZE as usize],
}

impl Indirect {
    fn set(&mut self, index: usize, value: u32) {
        put_u32(&mut self.data, index * 4, value);
    }
}

struct DirEnt {
    name: Vec<u8>,
    ino: u32,
    ftype: u8,
}

struct Fs {
    file: File,
    total_blocks: u32,
    groups: u32,
    gdt_blocks: u32,
    label: String,
    uuid: [u8; 16],
    /// Metadata blocks at the start of each group (super/GDT/bitmaps/table).
    meta_blocks: Vec<u32>,
    /// Data blocks allocated so far in each group.
    data_blocks: Vec<u32>,
    /// Used inodes per group (reserved inodes included in group 0).
    used_inodes: Vec<u32>,
    /// Directories per group (`bg_used_dirs_count`).
    used_dirs: Vec<u32>,
    next_block: u64,
    next_inode: u32,
    // Indirect pointer blocks, one level at a time (indices only increase
    // while writing one inode, so a single buffer per level is enough).
    single: Option<Indirect>,
    double: Option<Indirect>,
    double_single: Option<(u32, Indirect)>,
    triple: Option<Indirect>,
    triple_double: Option<(u32, Indirect)>,
    triple_single: Option<(u32, Indirect)>,
}

impl Fs {
    fn new(path: &Path, total_bytes: u64, label: &str) -> Result<Fs, String> {
        let total_blocks64 = total_bytes.div_ceil(BLOCK_SIZE);
        if total_blocks64 == 0 {
            return Err("image size must be at least one block".to_string());
        }
        if total_blocks64 > u32::MAX as u64 {
            return Err(format!("image too large: {total_blocks64} blocks"));
        }
        let total_blocks = total_blocks64 as u32;
        let groups = total_blocks.div_ceil(BLOCKS_PER_GROUP).max(1);
        let gdt_blocks = (groups as u64 * GD_SIZE as u64).div_ceil(BLOCK_SIZE) as u32;
        let mut meta_blocks = Vec::with_capacity(groups as usize);
        for g in 0..groups {
            let sb = if has_super(g) {
                1 + gdt_blocks + RESERVED_GDT_BLOCKS
            } else {
                0
            };
            meta_blocks.push(sb + 2 + INODE_TABLE_BLOCKS);
        }
        if total_blocks < meta_blocks[0] {
            return Err(format!(
                "image too small: {total_blocks} blocks (metadata needs {})",
                meta_blocks[0]
            ));
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(path)
            .map_err(|e| format!("cannot create {}: {e}", path.display()))?;
        file.set_len(total_blocks as u64 * BLOCK_SIZE)
            .map_err(|e| format!("cannot size {}: {e}", path.display()))?;

        // Deterministic UUID derived from the label: images of the same
        // label are reproducible byte for byte.
        let digest = sha256::sha256_bytes(label.as_bytes());
        let mut uuid = [0u8; 16];
        for (i, byte) in uuid.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&digest[i * 2..i * 2 + 2], 16).unwrap_or(0);
        }
        uuid[6] = (uuid[6] & 0x0f) | 0x40; // version 4
        uuid[8] = (uuid[8] & 0x3f) | 0x80; // RFC 4122 variant

        let mut used_inodes = vec![0u32; groups as usize];
        used_inodes[0] = RESERVED_INODES;
        Ok(Fs {
            file,
            total_blocks,
            groups,
            gdt_blocks,
            label: label.to_string(),
            uuid,
            meta_blocks,
            data_blocks: vec![0; groups as usize],
            used_inodes,
            used_dirs: vec![0; groups as usize],
            next_block: 0,
            next_inode: FIRST_INO,
            single: None,
            double: None,
            double_single: None,
            triple: None,
            triple_double: None,
            triple_single: None,
        })
    }

    fn blocks_in_group(&self, g: u32) -> u32 {
        (self.total_blocks - g * BLOCKS_PER_GROUP).min(BLOCKS_PER_GROUP)
    }

    fn total_inodes(&self) -> u32 {
        self.groups * INODES_PER_GROUP
    }

    fn alloc_block(&mut self) -> Result<u32, String> {
        loop {
            let g = (self.next_block / BLOCKS_PER_GROUP as u64) as u32;
            if g >= self.groups {
                return Err(format!(
                    "no space left in the image ({} blocks)",
                    self.total_blocks
                ));
            }
            let off = (self.next_block % BLOCKS_PER_GROUP as u64) as u32;
            if off < self.meta_blocks[g as usize] {
                self.next_block =
                    g as u64 * BLOCKS_PER_GROUP as u64 + self.meta_blocks[g as usize] as u64;
                continue;
            }
            if off >= self.blocks_in_group(g) {
                self.next_block = (g as u64 + 1) * BLOCKS_PER_GROUP as u64;
                continue;
            }
            self.data_blocks[g as usize] += 1;
            let b = self.next_block as u32;
            self.next_block += 1;
            return Ok(b);
        }
    }

    fn alloc_inode(&mut self, is_dir: bool) -> Result<u32, String> {
        if self.next_inode > self.total_inodes() {
            return Err(format!(
                "inode budget exhausted: all {} inodes are allocated",
                self.total_inodes()
            ));
        }
        let ino = self.next_inode;
        self.next_inode += 1;
        let g = ((ino - 1) / INODES_PER_GROUP) as usize;
        self.used_inodes[g] += 1;
        if is_dir {
            self.used_dirs[g] += 1;
        }
        Ok(ino)
    }

    fn write_block(&mut self, block: u32, data: &[u8]) -> Result<(), String> {
        debug_assert_eq!(data.len(), BLOCK_SIZE as usize);
        self.file
            .write_all_at(data, block as u64 * BLOCK_SIZE)
            .map_err(|e| format!("cannot write block {block}: {e}"))
    }

    fn alloc_indirect(&mut self, inode: &mut Inode) -> Result<Indirect, String> {
        let block = self.alloc_block()?;
        inode.sectors += BLOCK_SIZE as u32 / 512;
        Ok(Indirect {
            block,
            data: [0u8; BLOCK_SIZE as usize],
        })
    }

    fn flush_indirect(&mut self, ind: Indirect) -> Result<(), String> {
        self.write_block(ind.block, &ind.data)
    }

    /// Map one logical block of an inode. `data == None` leaves a hole (only
    /// used for sparse regular files); pointer blocks are created lazily for
    /// the first real block that needs them.
    fn map_block(
        &mut self,
        inode: &mut Inode,
        index: u64,
        data: Option<&[u8; BLOCK_SIZE as usize]>,
    ) -> Result<(), String> {
        let data = match data {
            Some(d) => d,
            None => return Ok(()),
        };
        if index < NDIR_BLOCKS {
            let b = self.alloc_block()?;
            inode.sectors += BLOCK_SIZE as u32 / 512;
            inode.block[index as usize] = b;
            self.write_block(b, data)?;
        } else if index < NDIR_BLOCKS + PTRS {
            let i = (index - NDIR_BLOCKS) as usize;
            if self.single.is_none() {
                let ind = self.alloc_indirect(inode)?;
                inode.block[12] = ind.block;
                self.single = Some(ind);
            }
            let b = self.alloc_block()?;
            inode.sectors += BLOCK_SIZE as u32 / 512;
            self.single.as_mut().unwrap().set(i, b);
            self.write_block(b, data)?;
        } else if index < NDIR_BLOCKS + PTRS + PTRS * PTRS {
            let rel = index - NDIR_BLOCKS - PTRS;
            let d = (rel / PTRS) as u32;
            let s = (rel % PTRS) as usize;
            if self.double.is_none() {
                let ind = self.alloc_indirect(inode)?;
                inode.block[13] = ind.block;
                self.double = Some(ind);
            }
            if self.double_single.as_ref().map(|(i, _)| *i) != Some(d) {
                if let Some((_, old)) = self.double_single.take() {
                    self.flush_indirect(old)?;
                }
                let ind = self.alloc_indirect(inode)?;
                self.double.as_mut().unwrap().set(d as usize, ind.block);
                self.double_single = Some((d, ind));
            }
            let b = self.alloc_block()?;
            inode.sectors += BLOCK_SIZE as u32 / 512;
            self.double_single.as_mut().unwrap().1.set(s, b);
            self.write_block(b, data)?;
        } else {
            let rel = index - NDIR_BLOCKS - PTRS - PTRS * PTRS;
            let d = (rel / (PTRS * PTRS)) as u32;
            let s = ((rel / PTRS) % PTRS) as u32;
            let t = (rel % PTRS) as usize;
            if self.triple.is_none() {
                let ind = self.alloc_indirect(inode)?;
                inode.block[14] = ind.block;
                self.triple = Some(ind);
            }
            if self.triple_double.as_ref().map(|(i, _)| *i) != Some(d) {
                if let Some((_, old)) = self.triple_single.take() {
                    self.flush_indirect(old)?;
                }
                if let Some((_, old)) = self.triple_double.take() {
                    self.flush_indirect(old)?;
                }
                let ind = self.alloc_indirect(inode)?;
                self.triple.as_mut().unwrap().set(d as usize, ind.block);
                self.triple_double = Some((d, ind));
            }
            if self.triple_single.as_ref().map(|(i, _)| *i) != Some(s) {
                if let Some((_, old)) = self.triple_single.take() {
                    self.flush_indirect(old)?;
                }
                let ind = self.alloc_indirect(inode)?;
                self.triple_double.as_mut().unwrap().1.set(s as usize, ind.block);
                self.triple_single = Some((s, ind));
            }
            let b = self.alloc_block()?;
            inode.sectors += BLOCK_SIZE as u32 / 512;
            self.triple_single.as_mut().unwrap().1.set(t, b);
            self.write_block(b, data)?;
        }
        Ok(())
    }

    fn finish_indirects(&mut self) -> Result<(), String> {
        if let Some((_, ind)) = self.triple_single.take() {
            self.flush_indirect(ind)?;
        }
        if let Some((_, ind)) = self.triple_double.take() {
            self.flush_indirect(ind)?;
        }
        if let Some(ind) = self.triple.take() {
            self.flush_indirect(ind)?;
        }
        if let Some((_, ind)) = self.double_single.take() {
            self.flush_indirect(ind)?;
        }
        if let Some(ind) = self.double.take() {
            self.flush_indirect(ind)?;
        }
        if let Some(ind) = self.single.take() {
            self.flush_indirect(ind)?;
        }
        Ok(())
    }

    fn inode_table_block(&self, g: u32) -> u32 {
        let sb = if has_super(g) {
            1 + self.gdt_blocks + RESERVED_GDT_BLOCKS
        } else {
            0
        };
        g * BLOCKS_PER_GROUP + sb + 2
    }

    fn write_inode(&mut self, ino: u32, inode: &Inode) -> Result<(), String> {
        let g = (ino - 1) / INODES_PER_GROUP;
        let idx = ((ino - 1) % INODES_PER_GROUP) as u64;
        let off = self.inode_table_block(g) as u64 * BLOCK_SIZE + idx * INODE_SIZE as u64;
        self.file
            .write_all_at(&inode.encode(), off)
            .map_err(|e| format!("cannot write inode {ino}: {e}"))
    }

    fn read_dir_sorted(dir: &Path) -> Result<Vec<(Vec<u8>, std::path::PathBuf)>, String> {
        use std::os::unix::ffi::OsStrExt;
        let rd = std::fs::read_dir(dir)
            .map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
        let mut names: Vec<(Vec<u8>, std::path::PathBuf)> = Vec::new();
        for e in rd {
            let e = e.map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
            names.push((e.file_name().as_bytes().to_vec(), e.path()));
        }
        names.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(names)
    }

    fn write_file(&mut self, src: &Path, ino: u32, meta: &Metadata) -> Result<(), String> {
        let mut inode = Inode {
            mode: S_IFREG | (meta.mode() & 0o7777) as u16,
            size: meta.len(),
            time: source_mtime(meta),
            links: 1,
            ..Default::default()
        };
        let mut f =
            File::open(src).map_err(|e| format!("cannot read {}: {e}", src.display()))?;
        let mut buf = vec![0u8; 1024 * 1024];
        let mut remaining = meta.len();
        let mut read_total: u64 = 0;
        let mut index: u64 = 0;
        while remaining > 0 {
            let want = remaining.min(buf.len() as u64) as usize;
            let mut got = 0usize;
            while got < want {
                match f.read(&mut buf[got..want]) {
                    Ok(0) => break,
                    Ok(n) => got += n,
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(e) => return Err(format!("cannot read {}: {e}", src.display())),
                }
            }
            if got == 0 {
                break;
            }
            for chunk in buf[..got].chunks(BLOCK_SIZE as usize) {
                let mut block = [0u8; BLOCK_SIZE as usize];
                block[..chunk.len()].copy_from_slice(chunk);
                if block.iter().any(|&b| b != 0) {
                    self.map_block(&mut inode, index, Some(&block))?;
                }
                index += 1;
            }
            read_total += got as u64;
            remaining -= got as u64;
            if got < want {
                break;
            }
        }
        if read_total < meta.len() {
            return Err(format!(
                "{} changed size while reading: got {read_total} of {} bytes",
                src.display(),
                meta.len()
            ));
        }
        // i_size reflects the bytes actually stored, never a stale stat().
        inode.size = read_total;
        self.finish_indirects()?;
        self.write_inode(ino, &inode)
    }

    fn write_symlink(&mut self, src: &Path, ino: u32, meta: &Metadata) -> Result<(), String> {
        use std::os::unix::ffi::OsStrExt;
        let target = std::fs::read_link(src)
            .map_err(|e| format!("cannot read link {}: {e}", src.display()))?;
        let bytes = target.as_os_str().as_bytes();
        let mut inode = Inode {
            mode: S_IFLNK | (meta.mode() & 0o7777) as u16,
            size: bytes.len() as u64,
            time: source_mtime(meta),
            links: 1,
            ..Default::default()
        };
        // e2fsck only accepts a fast symlink when the target is shorter than
        // the 60-byte i_block area (mke2fs makes a 60-byte target a slow link).
        if bytes.len() < 60 {
            // Fast symlink: the target lives in i_block itself.
            for (i, c) in bytes.chunks(4).enumerate() {
                let mut w = [0u8; 4];
                w[..c.len()].copy_from_slice(c);
                inode.block[i] = u32::from_le_bytes(w);
            }
        } else {
            let mut block = [0u8; BLOCK_SIZE as usize];
            block[..bytes.len()].copy_from_slice(bytes);
            self.map_block(&mut inode, 0, Some(&block))?;
            self.finish_indirects()?;
        }
        self.write_inode(ino, &inode)
    }

    /// Builds inode 7 (the resize inode) so the reserved GDT area is
    /// accounted for exactly like `mke2fs -O resize_inode`: the reserved
    /// blocks are mapped as indirect blocks, otherwise e2fsck reports them
    /// as "block bitmap differences".
    fn write_resize_inode(&mut self) -> Result<(), String> {
        let apb = (BLOCK_SIZE / 4) as usize;
        let dindir = self.alloc_block()?;
        let mut inode = Inode {
            mode: S_IFREG | 0o600,
            size: ((apb * apb + apb + NDIR_BLOCKS as usize) * BLOCK_SIZE as usize) as u64,
            links: 1,
            sectors: 8, // the double indirect block itself
            ..Default::default()
        };
        inode.block[13] = dindir;
        let backups = backup_groups(self.groups);
        let mut dind = [0u8; BLOCK_SIZE as usize];
        for rsv in 0..RESERVED_GDT_BLOCKS {
            let gdt_off = (self.gdt_blocks + rsv) as usize % apb;
            let gdt_blk = 1 + self.gdt_blocks + rsv;
            put_u32(&mut dind, gdt_off * 4, gdt_blk);
            let mut ind = [0u8; BLOCK_SIZE as usize];
            for (i, grp) in backups.iter().enumerate() {
                put_u32(&mut ind, i * 4, gdt_blk + grp * BLOCKS_PER_GROUP);
            }
            self.write_block(gdt_blk, &ind)?;
            inode.sectors += 8 * (1 + backups.len() as u32);
        }
        self.write_block(dindir, &dind)?;
        self.write_inode(7, &inode)
    }

    /// mke2fs always creates /lost+found (inode 11, four blocks, mode 0700).
    /// e2fsck -fy re-creates it when missing, which would make `storage grow`
    /// see a modified filesystem, so the native writer does the same.
    fn write_lost_and_found(&mut self, parent: u32) -> Result<u32, String> {        let ino = self.alloc_inode(true)?;
        let entries = [
            DirEnt {
                name: b".".to_vec(),
                ino,
                ftype: FT_DIR,
            },
            DirEnt {
                name: b"..".to_vec(),
                ino: parent,
                ftype: FT_DIR,
            },
        ];
        let blocks = pack_dir(&entries);
        let mut inode = Inode {
            mode: S_IFDIR | 0o700,
            size: 4 * BLOCK_SIZE,
            links: 2,
            ..Default::default()
        };
        self.map_block(&mut inode, 0, Some(&blocks[0]))?;
        // The spare blocks are empty directory blocks (inode 0, rec_len 4096).
        let mut empty = [0u8; BLOCK_SIZE as usize];
        put_u16(&mut empty, 4, BLOCK_SIZE as u16);
        for i in 1..4u64 {
            self.map_block(&mut inode, i, Some(&empty))?;
        }
        self.finish_indirects()?;
        self.write_inode(ino, &inode)?;
        Ok(ino)
    }

    fn populate(&mut self, ino: u32, parent: u32, src: &Path, depth: u32) -> Result<(), String> {
        if depth > 1000 {
            return Err(format!("source tree is too deep at {}", src.display()));
        }
        let meta = std::fs::symlink_metadata(src)
            .map_err(|e| format!("cannot stat {}: {e}", src.display()))?;
        let mut entries = vec![
            DirEnt {
                name: b".".to_vec(),
                ino,
                ftype: FT_DIR,
            },
            DirEnt {
                name: b"..".to_vec(),
                ino: parent,
                ftype: FT_DIR,
            },
        ];
        let mut subdirs = 0u32;
        // The root gets a lost+found unless the source already provides one.
        let has_lf = std::fs::symlink_metadata(src.join("lost+found"))
            .map(|m| m.is_dir())
            .unwrap_or(false);
        if depth == 0 && !has_lf {
            let lf = self.write_lost_and_found(ino)?;
            entries.push(DirEnt {
                name: b"lost+found".to_vec(),
                ino: lf,
                ftype: FT_DIR,
            });
            subdirs += 1;
        }
        for (name, path) in Self::read_dir_sorted(src)? {
            if name.len() > 255 {
                return Err(format!("file name too long: {}", path.display()));
            }
            let cmeta = std::fs::symlink_metadata(&path)
                .map_err(|e| format!("cannot stat {}: {e}", path.display()))?;
            let ft = cmeta.file_type();
            if ft.is_dir() {
                let child = self.alloc_inode(true)?;
                entries.push(DirEnt {
                    name,
                    ino: child,
                    ftype: FT_DIR,
                });
                subdirs += 1;
                self.populate(child, ino, &path, depth + 1)?;
            } else if ft.is_file() {
                let child = self.alloc_inode(false)?;
                entries.push(DirEnt {
                    name,
                    ino: child,
                    ftype: FT_REG,
                });
                self.write_file(&path, child, &cmeta)?;
            } else if ft.is_symlink() {
                let child = self.alloc_inode(false)?;
                entries.push(DirEnt {
                    name,
                    ino: child,
                    ftype: FT_LNK,
                });
                self.write_symlink(&path, child, &cmeta)?;
            }
            // Sockets, fifos and device nodes are skipped silently, like the
            // extractor does.
        }
        let blocks = pack_dir(&entries);
        let mut inode = Inode {
            mode: S_IFDIR | (meta.mode() & 0o7777) as u16,
            size: blocks.len() as u64 * BLOCK_SIZE,
            time: source_mtime(&meta),
            links: (2 + subdirs) as u16,
            ..Default::default()
        };
        for (i, block) in blocks.iter().enumerate() {
            self.map_block(&mut inode, i as u64, Some(block))?;
        }
        self.finish_indirects()?;
        self.write_inode(ino, &inode)
    }

    fn populate_empty_root(&mut self) -> Result<(), String> {
        let lf = self.write_lost_and_found(ROOT_INO)?;
        let entries = vec![
            DirEnt {
                name: b".".to_vec(),
                ino: ROOT_INO,
                ftype: FT_DIR,
            },
            DirEnt {
                name: b"..".to_vec(),
                ino: ROOT_INO,
                ftype: FT_DIR,
            },
            DirEnt {
                name: b"lost+found".to_vec(),
                ino: lf,
                ftype: FT_DIR,
            },
        ];
        let blocks = pack_dir(&entries);
        let mut inode = Inode {
            mode: S_IFDIR | 0o755,
            size: BLOCK_SIZE,
            links: 3, // "." + ".." + the lost+found subdirectory
            ..Default::default()
        };
        self.map_block(&mut inode, 0, Some(&blocks[0]))?;
        self.write_inode(ROOT_INO, &inode)
    }

    fn encode_super(&self, free_blocks: u32, free_inodes: u32) -> [u8; 1024] {
        let mut sb = [0u8; 1024];
        put_u32(&mut sb, 0, self.total_inodes());
        put_u32(&mut sb, 4, self.total_blocks);
        // 5% reserved for root (same floor division as mke2fs).
        put_u32(&mut sb, 8, (self.total_blocks as u64 * 5 / 100) as u32);
        put_u32(&mut sb, 12, free_blocks);
        put_u32(&mut sb, 16, free_inodes);
        put_u32(&mut sb, 20, 0); // s_first_data_block (4 KiB blocks)
        put_u32(&mut sb, 24, 2); // s_log_block_size
        put_u32(&mut sb, 28, 2); // s_log_frag_size
        put_u32(&mut sb, 32, BLOCKS_PER_GROUP);
        put_u32(&mut sb, 36, BLOCKS_PER_GROUP);
        put_u32(&mut sb, 40, INODES_PER_GROUP);
        // s_mtime = s_wtime = 0 keeps images reproducible.
        put_u16(&mut sb, 54, 0xffff); // s_max_mnt_count = -1
        put_u16(&mut sb, 56, 0xef53); // s_magic
        put_u16(&mut sb, 58, 1); // s_state = clean
        put_u16(&mut sb, 60, 1); // s_errors = continue
        put_u32(&mut sb, 76, 1); // s_rev_level = dynamic
        put_u32(&mut sb, 84, FIRST_INO);
        put_u16(&mut sb, 88, INODE_SIZE as u16);
        put_u16(&mut sb, 206, RESERVED_GDT_BLOCKS as u16);
        put_u32(&mut sb, 92, COMPAT_RESIZE_INODE); // s_feature_compat
        put_u32(&mut sb, 96, INCOMPAT_FILETYPE);
        put_u32(
            &mut sb,
            100,
            RO_COMPAT_SPARSE_SUPER | RO_COMPAT_LARGE_FILE | RO_COMPAT_HUGE_FILE,
        );
        sb[104..120].copy_from_slice(&self.uuid);
        let label = self.label.as_bytes();
        let n = label.len().min(16);
        sb[120..120 + n].copy_from_slice(&label[..n]);
        sb[252] = 1; // s_def_hash_version = half_md4
        sb
    }

    fn finish(&mut self) -> Result<(), String> {
        let mut free_blocks = 0u64;
        let mut free_inodes = 0u64;
        let mut gdt = vec![0u8; self.gdt_blocks as usize * BLOCK_SIZE as usize];
        for g in 0..self.groups {
            let start = g * BLOCKS_PER_GROUP;
            let blocks_in_group = self.blocks_in_group(g);
            let sb = if has_super(g) {
                1 + self.gdt_blocks + RESERVED_GDT_BLOCKS
            } else {
                0
            };
            let bb = start + sb;
            let ib = bb + 1;
            let it = ib + 1;
            let used = self.meta_blocks[g as usize] + self.data_blocks[g as usize];
            if used > blocks_in_group {
                return Err(format!(
                    "internal error: group {g} over-allocated ({used} > {blocks_in_group})"
                ));
            }
            let group_free = blocks_in_group - used;

            let mut bm = [0u8; BLOCK_SIZE as usize];
            for i in 0..used as usize {
                bm[i / 8] |= 1 << (i % 8);
            }
            // Tail bits of a partial last group are marked used, like mke2fs.
            for i in blocks_in_group as usize..BLOCKS_PER_GROUP as usize {
                bm[i / 8] |= 1 << (i % 8);
            }
            self.write_block(bb, &bm)?;

            let mut im = [0u8; BLOCK_SIZE as usize];
            let used_ino = self.used_inodes[g as usize];
            for i in 0..used_ino as usize {
                im[i / 8] |= 1 << (i % 8);
            }
            // The bitmap block is larger than inodes_per_group; e2fsck wants
            // the padding bits set (mke2fs does the same).
            for i in INODES_PER_GROUP as usize..BLOCK_SIZE as usize * 8 {
                im[i / 8] |= 1 << (i % 8);
            }
            self.write_block(ib, &im)?;

            let d = g as usize * GD_SIZE as usize;
            put_u32(&mut gdt, d, bb);
            put_u32(&mut gdt, d + 4, ib);
            put_u32(&mut gdt, d + 8, it);
            put_u16(&mut gdt, d + 12, group_free as u16);
            put_u16(&mut gdt, d + 14, (INODES_PER_GROUP - used_ino) as u16);
            put_u16(&mut gdt, d + 16, self.used_dirs[g as usize] as u16);
            free_blocks += group_free as u64;
            free_inodes += (INODES_PER_GROUP - used_ino) as u64;
        }

        // Primary GDT at block 1.
        for (i, chunk) in gdt.chunks(BLOCK_SIZE as usize).enumerate() {
            self.write_block(1 + i as u32, chunk)?;
        }
        let sb = self.encode_super(free_blocks as u32, free_inodes as u32);
        self.file
            .write_all_at(&sb, 1024)
            .map_err(|e| format!("cannot write superblock: {e}"))?;

        // Sparse-super backups. mke2fs stores the backup superblock at the
        // start of the group's first block (the primary sits at byte 1024)
        // with s_state cleared, followed by a full copy of the GDT.
        for g in 1..self.groups {
            if !has_super(g) {
                continue;
            }
            let start = g * BLOCKS_PER_GROUP;
            let mut bsb = sb;
            put_u16(&mut bsb, 58, 0);
            put_u16(&mut bsb, 90, g as u16);
            self.file
                .write_all_at(&bsb, start as u64 * BLOCK_SIZE)
                .map_err(|e| format!("cannot write backup superblock: {e}"))?;
            for (i, chunk) in gdt.chunks(BLOCK_SIZE as usize).enumerate() {
                self.write_block(start + 1 + i as u32, chunk)?;
            }
        }
        self.file
            .sync_all()
            .map_err(|e| format!("cannot flush image: {e}"))
    }
}

/// Directory entries packed into 4 KiB blocks (linear directories).
fn pack_dir(entries: &[DirEnt]) -> Vec<[u8; BLOCK_SIZE as usize]> {
    let mut blocks: Vec<[u8; BLOCK_SIZE as usize]> = vec![[0u8; BLOCK_SIZE as usize]];
    let mut off = 0usize;
    let mut last = 0usize;
    for e in entries {
        let need = (8 + e.name.len() + 3) & !3;
        if off + need > BLOCK_SIZE as usize {
            let rec = (BLOCK_SIZE as usize - last) as u16;
            let b = blocks.last_mut().unwrap();
            put_u16(b, last + 4, rec);
            blocks.push([0u8; BLOCK_SIZE as usize]);
            off = 0;
        }
        let b = blocks.last_mut().unwrap();
        put_u32(b, off, e.ino);
        put_u16(b, off + 4, need as u16);
        b[off + 6] = e.name.len() as u8;
        b[off + 7] = e.ftype;
        b[off + 8..off + 8 + e.name.len()].copy_from_slice(&e.name);
        last = off;
        off += need;
    }
    let rec = (BLOCK_SIZE as usize - last) as u16;
    put_u16(blocks.last_mut().unwrap(), last + 4, rec);
    blocks
}

fn count_tree(root: &Path) -> Result<u64, String> {
    let mut n = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for (_, path) in Fs::read_dir_sorted(&dir)? {
            let meta = std::fs::symlink_metadata(&path)
                .map_err(|e| format!("cannot stat {}: {e}", path.display()))?;
            let ft = meta.file_type();
            if ft.is_dir() {
                n += 1;
                stack.push(path);
            } else if ft.is_file() || ft.is_symlink() {
                n += 1;
            }
        }
    }
    Ok(n)
}

/// Create an ext4-mountable image at `path` with `total_bytes` (rounded up to
/// a 4 KiB block), labelled `label`, populated from `source` when given.
/// The file is sparse: only metadata and non-zero data blocks are written.
pub fn create_image(
    path: &Path,
    total_bytes: u64,
    label: &str,
    source: Option<&Path>,
) -> Result<(), String> {
    match build_image(path, total_bytes, label, source) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(path);
            Err(e)
        }
    }
}

fn build_image(
    path: &Path,
    total_bytes: u64,
    label: &str,
    source: Option<&Path>,
) -> Result<(), String> {
    let needed = match source {
        Some(src) => count_tree(src)?,
        None => 0,
    };
    let mut fs = Fs::new(path, total_bytes, label)?;
    // Inodes 1..10 are reserved and inode 11 is /lost+found (unless the
    // source brings its own, in which case it is counted in `needed`).
    let synth_lf = match source {
        Some(src) => !std::fs::symlink_metadata(src.join("lost+found"))
            .map(|m| m.is_dir())
            .unwrap_or(false),
        None => true,
    };
    let reserved = if synth_lf { FIRST_INO } else { RESERVED_INODES } as u64;
    let available = fs.total_inodes() as u64 - reserved;
    if needed > available {
        return Err(format!(
            "inode budget exhausted: need {needed} inodes, {available} available"
        ));
    }
    // The root directory is inode 2, already part of the reserved inodes.
    fs.used_dirs[0] += 1;
    match source {
        Some(src) => fs.populate(ROOT_INO, ROOT_INO, src, 0)?,
        None => fs.populate_empty_root()?,
    }
    fs.write_resize_inode()?;
    fs.finish()
}

// ---------------------------------------------------------------------------
// In-place image operations (repair, storage grow)
// ---------------------------------------------------------------------------

fn now_secs() -> u32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs().min(u32::MAX as u64) as u32)
        .unwrap_or(0)
}

fn rd_u16(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([buf[off], buf[off + 1]])
}

fn rd_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn bit(bm: &[u8], i: usize) -> bool {
    bm[i / 8] & (1 << (i % 8)) != 0
}

fn set_bit(bm: &mut [u8], i: usize) {
    bm[i / 8] |= 1 << (i % 8);
}

fn clear_bit(bm: &mut [u8], i: usize) {
    bm[i / 8] &= !(1 << (i % 8));
}

impl Inode {
    fn decode(b: &[u8]) -> Inode {
        let mut block = [0u32; 15];
        for (i, p) in block.iter_mut().enumerate() {
            *p = rd_u32(b, 40 + i * 4);
        }
        let mut size = rd_u32(b, 4) as u64;
        if b.len() >= 112 {
            size |= (rd_u32(b, 108) as u64) << 32;
        }
        Inode {
            mode: rd_u16(b, 0),
            size,
            time: rd_u32(b, 16),
            links: rd_u16(b, 26),
            sectors: rd_u32(b, 28),
            file_acl: rd_u32(b, 104),
            block,
        }
    }
}

/// An image opened for in-place edits, with the group descriptor table and
/// the block/inode bitmaps cached in memory.
struct Img {
    file: File,
    writable: bool,
    block_size: u32,
    total_blocks: u32,
    groups: u32,
    gdt_blocks: u32,
    desc_size: u32,
    inodes_count: u32,
    inodes_per_group: u32,
    inode_size: u32,
    blocks_per_group: u32,
    first_data_block: u32,
    gdt: Vec<u8>,
    sb: [u8; 1024],
    bbm: Vec<Option<Vec<u8>>>,
    ibm: Vec<Option<Vec<u8>>>,
    bdirty: Vec<bool>,
    idirty: Vec<bool>,
    sb_dirty: bool,
}

impl Img {
    fn open(path: &Path, writable: bool) -> Result<Img, String> {
        let file = OpenOptions::new()
            .read(true)
            .write(writable)
            .open(path)
            .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
        let mut sb = [0u8; 1024];
        file.read_exact_at(&mut sb, 1024)
            .map_err(|e| format!("cannot read superblock from {}: {e}", path.display()))?;
        if rd_u16(&sb, 56) != 0xef53 {
            return Err(format!(
                "{}: not an ext4 filesystem (bad superblock magic)",
                path.display()
            ));
        }
        let log = rd_u32(&sb, 24);
        if log > 6 {
            return Err(format!("{}: unsupported block size", path.display()));
        }
        let block_size = 1024u32 << log;
        let total_blocks = rd_u32(&sb, 4);
        let first_data_block = rd_u32(&sb, 20);
        let blocks_per_group = rd_u32(&sb, 32);
        let inodes_per_group = rd_u32(&sb, 40);
        let inodes_count = rd_u32(&sb, 0);
        if blocks_per_group == 0 || inodes_per_group == 0 || total_blocks == 0 {
            return Err(format!("{}: invalid ext4 geometry", path.display()));
        }
        let raw_inode_size = rd_u16(&sb, 88);
        let inode_size = if raw_inode_size == 0 {
            128
        } else {
            raw_inode_size as u32
        };
        if inode_size < 128 || inode_size > block_size {
            return Err(format!("{}: unsupported inode size {inode_size}", path.display()));
        }
        let incompat = rd_u32(&sb, 96);
        let ro_compat = rd_u32(&sb, 100);
        if writable && ro_compat & RO_COMPAT_METADATA_CSUM != 0 {
            return Err(format!(
                "{}: metadata_csum images cannot be edited in place",
                path.display()
            ));
        }
        let desc_size = if incompat & INCOMPAT_64BIT != 0 {
            (rd_u16(&sb, 254) as u32).max(64)
        } else {
            32
        };
        if total_blocks <= first_data_block {
            return Err(format!("{}: invalid ext4 geometry", path.display()));
        }
        let groups = (total_blocks - first_data_block).div_ceil(blocks_per_group);
        let gdt_blocks = (groups as u64 * desc_size as u64).div_ceil(block_size as u64) as u32;
        let gdt_start = first_data_block + 1;
        let mut gdt = vec![0u8; gdt_blocks as usize * block_size as usize];
        file.read_exact_at(&mut gdt, gdt_start as u64 * block_size as u64)
            .map_err(|e| format!("cannot read group descriptors: {e}"))?;
        let n = groups as usize;
        Ok(Img {
            file,
            writable,
            block_size,
            total_blocks,
            groups,
            gdt_blocks,
            desc_size,
            inodes_count,
            inodes_per_group,
            inode_size,
            blocks_per_group,
            first_data_block,
            gdt,
            sb,
            bbm: vec![None; n],
            ibm: vec![None; n],
            bdirty: vec![false; n],
            idirty: vec![false; n],
            sb_dirty: false,
        })
    }

    fn group_start(&self, g: u32) -> u32 {
        self.first_data_block + g * self.blocks_per_group
    }

    fn blocks_in_group(&self, g: u32) -> u32 {
        self.total_blocks
            .saturating_sub(self.group_start(g))
            .min(self.blocks_per_group)
    }

    fn inodes_in_group(&self, g: u32) -> u32 {
        self.inodes_count
            .saturating_sub(g * self.inodes_per_group)
            .min(self.inodes_per_group)
    }

    fn ptrs(&self) -> u64 {
        self.block_size as u64 / 4
    }

    fn gd_off(&self, g: u32) -> usize {
        g as usize * self.desc_size as usize
    }

    fn bg_block_bitmap(&self, g: u32) -> u32 {
        rd_u32(&self.gdt, self.gd_off(g))
    }

    fn bg_inode_bitmap(&self, g: u32) -> u32 {
        rd_u32(&self.gdt, self.gd_off(g) + 4)
    }

    fn bg_inode_table(&self, g: u32) -> u32 {
        rd_u32(&self.gdt, self.gd_off(g) + 8)
    }

    fn bg_free_blocks(&self, g: u32) -> u16 {
        rd_u16(&self.gdt, self.gd_off(g) + 12)
    }

    fn set_bg_free_blocks(&mut self, g: u32, v: u16) {
        let o = self.gd_off(g) + 12;
        put_u16(&mut self.gdt, o, v);
    }

    fn bg_free_inodes(&self, g: u32) -> u16 {
        rd_u16(&self.gdt, self.gd_off(g) + 14)
    }

    fn set_bg_free_inodes(&mut self, g: u32, v: u16) {
        let o = self.gd_off(g) + 14;
        put_u16(&mut self.gdt, o, v);
    }

    fn bg_used_dirs(&self, g: u32) -> u16 {
        rd_u16(&self.gdt, self.gd_off(g) + 16)
    }

    fn set_bg_used_dirs(&mut self, g: u32, v: u16) {
        let o = self.gd_off(g) + 16;
        put_u16(&mut self.gdt, o, v);
    }

    fn read_block(&self, b: u32) -> Result<Vec<u8>, String> {
        let mut buf = vec![0u8; self.block_size as usize];
        self.file
            .read_exact_at(&mut buf, b as u64 * self.block_size as u64)
            .map_err(|e| format!("cannot read block {b}: {e}"))?;
        Ok(buf)
    }

    fn write_block(&mut self, b: u32, data: &[u8]) -> Result<(), String> {
        if !self.writable {
            return Err("image is opened read-only".to_string());
        }
        self.file
            .write_all_at(data, b as u64 * self.block_size as u64)
            .map_err(|e| format!("cannot write block {b}: {e}"))
    }

    fn load_bbitmap(&mut self, g: u32) -> Result<(), String> {
        if self.bbm[g as usize].is_none() {
            let b = self.bg_block_bitmap(g);
            self.bbm[g as usize] = Some(self.read_block(b)?);
        }
        Ok(())
    }

    fn load_ibitmap(&mut self, g: u32) -> Result<(), String> {
        if self.ibm[g as usize].is_none() {
            let b = self.bg_inode_bitmap(g);
            self.ibm[g as usize] = Some(self.read_block(b)?);
        }
        Ok(())
    }

    fn alloc_block(&mut self) -> Result<u32, String> {
        for g in 0..self.groups {
            self.load_bbitmap(g)?;
            let big = self.blocks_in_group(g) as usize;
            let mut found = None;
            {
                let bm = self.bbm[g as usize].as_ref().unwrap();
                for i in 0..big {
                    if !bit(bm, i) {
                        found = Some(i as u32);
                        break;
                    }
                }
            }
            if let Some(i) = found {
                let f = self.bg_free_blocks(g).checked_sub(1).ok_or_else(|| {
                    format!("group {g}: free block count underflow")
                })?;
                let sf = rd_u32(&self.sb, 12)
                    .checked_sub(1)
                    .ok_or_else(|| "superblock free block count underflow".to_string())?;
                set_bit(self.bbm[g as usize].as_mut().unwrap(), i as usize);
                self.bdirty[g as usize] = true;
                self.set_bg_free_blocks(g, f);
                put_u32(&mut self.sb, 12, sf);
                self.sb_dirty = true;
                return Ok(self.group_start(g) + i);
            }
        }
        Err("no free blocks left in the image".to_string())
    }

    fn free_block(&mut self, b: u32) -> Result<(), String> {
        if b < self.first_data_block {
            return Err(format!("block {b} is out of range"));
        }
        let rel = b - self.first_data_block;
        let g = rel / self.blocks_per_group;
        let i = (rel % self.blocks_per_group) as usize;
        if g >= self.groups || i >= self.blocks_in_group(g) as usize {
            return Err(format!("block {b} is out of range"));
        }
        self.load_bbitmap(g)?;
        if !bit(self.bbm[g as usize].as_ref().unwrap(), i) {
            return Err(format!("block {b} is already free"));
        }
        let f = self
            .bg_free_blocks(g)
            .checked_add(1)
            .ok_or_else(|| format!("group {g}: free block count overflow"))?;
        let sf = rd_u32(&self.sb, 12)
            .checked_add(1)
            .ok_or_else(|| "superblock free block count overflow".to_string())?;
        clear_bit(self.bbm[g as usize].as_mut().unwrap(), i);
        self.bdirty[g as usize] = true;
        self.set_bg_free_blocks(g, f);
        put_u32(&mut self.sb, 12, sf);
        self.sb_dirty = true;
        Ok(())
    }

    fn alloc_inode(&mut self, is_dir: bool) -> Result<u32, String> {
        for g in 0..self.groups {
            self.load_ibitmap(g)?;
            let n = self.inodes_in_group(g) as usize;
            let mut found = None;
            {
                let bm = self.ibm[g as usize].as_mut().unwrap();
                for i in 0..n {
                    if !bit(bm, i) {
                        set_bit(bm, i);
                        found = Some(i as u32);
                        break;
                    }
                }
            }
            if let Some(i) = found {
                self.idirty[g as usize] = true;
                let f = self.bg_free_inodes(g).wrapping_sub(1);
                self.set_bg_free_inodes(g, f);
                let sf = rd_u32(&self.sb, 16).wrapping_sub(1);
                put_u32(&mut self.sb, 16, sf);
                if is_dir {
                    let d = self.bg_used_dirs(g).wrapping_add(1);
                    self.set_bg_used_dirs(g, d);
                }
                self.sb_dirty = true;
                return Ok(g * self.inodes_per_group + i + 1);
            }
        }
        Err("no free inodes left in the image".to_string())
    }

    fn read_inode(&mut self, ino: u32) -> Result<Inode, String> {
        if ino == 0 || ino > self.inodes_count {
            return Err(format!("invalid inode number {ino}"));
        }
        let g = (ino - 1) / self.inodes_per_group;
        let idx = (ino - 1) % self.inodes_per_group;
        let off = self.bg_inode_table(g) as u64 * self.block_size as u64
            + idx as u64 * self.inode_size as u64;
        let mut buf = vec![0u8; self.inode_size as usize];
        self.file
            .read_exact_at(&mut buf, off)
            .map_err(|e| format!("cannot read inode {ino}: {e}"))?;
        Ok(Inode::decode(&buf))
    }

    fn write_inode(&mut self, ino: u32, inode: &Inode) -> Result<(), String> {
        if !self.writable {
            return Err("image is opened read-only".to_string());
        }
        if ino == 0 || ino > self.inodes_count {
            return Err(format!("invalid inode number {ino}"));
        }
        let g = (ino - 1) / self.inodes_per_group;
        let idx = (ino - 1) % self.inodes_per_group;
        let off = self.bg_inode_table(g) as u64 * self.block_size as u64
            + idx as u64 * self.inode_size as u64;
        let mut buf = vec![0u8; self.inode_size as usize];
        buf[..INODE_SIZE as usize].copy_from_slice(&inode.encode());
        self.file
            .write_all_at(&buf, off)
            .map_err(|e| format!("cannot write inode {ino}: {e}"))
    }

    fn sync(&mut self) -> Result<(), String> {
        if !self.writable {
            return Ok(());
        }
        for g in 0..self.groups {
            if self.bdirty[g as usize] {
                let b = self.bg_block_bitmap(g);
                let data = self.bbm[g as usize].take().unwrap();
                self.write_block(b, &data)?;
                self.bbm[g as usize] = Some(data);
                self.bdirty[g as usize] = false;
            }
            if self.idirty[g as usize] {
                let b = self.bg_inode_bitmap(g);
                let data = self.ibm[g as usize].take().unwrap();
                self.write_block(b, &data)?;
                self.ibm[g as usize] = Some(data);
                self.idirty[g as usize] = false;
            }
        }
        let gdt_start = self.first_data_block + 1;
        for i in 0..self.gdt_blocks {
            let off = i as usize * self.block_size as usize;
            let chunk = self.gdt[off..off + self.block_size as usize].to_vec();
            self.write_block(gdt_start + i, &chunk)?;
        }
        if self.sb_dirty {
            self.file
                .write_all_at(&self.sb, 1024)
                .map_err(|e| format!("cannot write superblock: {e}"))?;
            self.sb_dirty = false;
        }
        self.file
            .sync_all()
            .map_err(|e| format!("cannot flush image: {e}"))
    }
}

impl Img {
    fn ptr_at(&mut self, block: u32, index: usize) -> Result<u32, String> {
        let data = self.read_block(block)?;
        Ok(rd_u32(&data, index * 4))
    }

    fn set_ptr(&mut self, block: u32, index: usize, value: u32) -> Result<(), String> {
        let mut data = self.read_block(block)?;
        put_u32(&mut data, index * 4, value);
        self.write_block(block, &data)
    }

    /// Physical block for logical block `index` of an inode, following the
    /// direct/single/double/triple indirect map.
    fn inode_block(&mut self, inode: &Inode, index: u64) -> Result<Option<u32>, String> {
        let p = self.ptrs();
        if index < NDIR_BLOCKS {
            let b = inode.block[index as usize];
            return Ok((b != 0).then_some(b));
        }
        let mut rel = index - NDIR_BLOCKS;
        if rel < p {
            let s = inode.block[12];
            if s == 0 {
                return Ok(None);
            }
            let b = self.ptr_at(s, rel as usize)?;
            return Ok((b != 0).then_some(b));
        }
        rel -= p;
        if rel < p * p {
            let d = inode.block[13];
            if d == 0 {
                return Ok(None);
            }
            let ds = self.ptr_at(d, (rel / p) as usize)?;
            if ds == 0 {
                return Ok(None);
            }
            let b = self.ptr_at(ds, (rel % p) as usize)?;
            return Ok((b != 0).then_some(b));
        }
        rel -= p * p;
        let t = inode.block[14];
        if t == 0 {
            return Ok(None);
        }
        let td = self.ptr_at(t, (rel / (p * p)) as usize)?;
        if td == 0 {
            return Ok(None);
        }
        let ts = self.ptr_at(td, ((rel / p) % p) as usize)?;
        if ts == 0 {
            return Ok(None);
        }
        let b = self.ptr_at(ts, (rel % p) as usize)?;
        Ok((b != 0).then_some(b))
    }

    /// Like `inode_block`, but allocates the data block and any missing
    /// indirect blocks. Keeps `i_blocks` exact.
    fn inode_block_alloc(&mut self, inode: &mut Inode, index: u64) -> Result<u32, String> {
        let p = self.ptrs();
        let bs = self.block_size as usize;
        let zero = vec![0u8; bs];
        if index < NDIR_BLOCKS {
            if inode.block[index as usize] == 0 {
                let b = self.alloc_block()?;
                inode.block[index as usize] = b;
                inode.sectors += self.block_size / 512;
            }
            return Ok(inode.block[index as usize]);
        }
        let mut rel = index - NDIR_BLOCKS;
        if rel < p {
            let i = rel as usize;
            if inode.block[12] == 0 {
                let pb = self.alloc_block()?;
                self.write_block(pb, &zero)?;
                inode.block[12] = pb;
                inode.sectors += self.block_size / 512;
            }
            let s = inode.block[12];
            let mut b = self.ptr_at(s, i)?;
            if b == 0 {
                b = self.alloc_block()?;
                self.set_ptr(s, i, b)?;
                inode.sectors += self.block_size / 512;
            }
            return Ok(b);
        }
        rel -= p;
        if rel < p * p {
            let d = (rel / p) as usize;
            let s = (rel % p) as usize;
            if inode.block[13] == 0 {
                let pb = self.alloc_block()?;
                self.write_block(pb, &zero)?;
                inode.block[13] = pb;
                inode.sectors += self.block_size / 512;
            }
            let db = inode.block[13];
            let mut ds = self.ptr_at(db, d)?;
            if ds == 0 {
                ds = self.alloc_block()?;
                self.write_block(ds, &zero)?;
                self.set_ptr(db, d, ds)?;
                inode.sectors += self.block_size / 512;
            }
            let mut b = self.ptr_at(ds, s)?;
            if b == 0 {
                b = self.alloc_block()?;
                self.set_ptr(ds, s, b)?;
                inode.sectors += self.block_size / 512;
            }
            return Ok(b);
        }
        rel -= p * p;
        let td = (rel / (p * p)) as usize;
        let ts = ((rel / p) % p) as usize;
        let t = (rel % p) as usize;
        if inode.block[14] == 0 {
            let pb = self.alloc_block()?;
            self.write_block(pb, &zero)?;
            inode.block[14] = pb;
            inode.sectors += self.block_size / 512;
        }
        let tb = inode.block[14];
        let mut tdb = self.ptr_at(tb, td)?;
        if tdb == 0 {
            tdb = self.alloc_block()?;
            self.write_block(tdb, &zero)?;
            self.set_ptr(tb, td, tdb)?;
            inode.sectors += self.block_size / 512;
        }
        let mut tsb = self.ptr_at(tdb, ts)?;
        if tsb == 0 {
            tsb = self.alloc_block()?;
            self.write_block(tsb, &zero)?;
            self.set_ptr(tdb, ts, tsb)?;
            inode.sectors += self.block_size / 512;
        }
        let mut b = self.ptr_at(tsb, t)?;
        if b == 0 {
            b = self.alloc_block()?;
            self.set_ptr(tsb, t, b)?;
            inode.sectors += self.block_size / 512;
        }
        Ok(b)
    }

    /// Frees every data and pointer block of an inode and zeroes its map.
    fn truncate_inode(&mut self, inode: &mut Inode) -> Result<(), String> {
        // A fast symlink stores its target inside i_block; those words are
        // not block pointers.
        if inode.mode & S_IFMT == S_IFLNK && inode.sectors == 0 {
            inode.block = [0; 15];
            inode.size = 0;
            return Ok(());
        }
        if inode.file_acl != 0 {
            self.free_block(inode.file_acl)?;
            inode.file_acl = 0;
        }
        let p = self.ptrs() as usize;
        for i in 0..12 {
            let b = inode.block[i];
            if b != 0 {
                self.free_block(b)?;
                inode.block[i] = 0;
            }
        }
        let s = inode.block[12];
        if s != 0 {
            let data = self.read_block(s)?;
            for i in 0..p {
                let b = rd_u32(&data, i * 4);
                if b != 0 {
                    self.free_block(b)?;
                }
            }
            self.free_block(s)?;
            inode.block[12] = 0;
        }
        let d = inode.block[13];
        if d != 0 {
            let data = self.read_block(d)?;
            for i in 0..p {
                let ds = rd_u32(&data, i * 4);
                if ds == 0 {
                    continue;
                }
                let ddata = self.read_block(ds)?;
                for j in 0..p {
                    let b = rd_u32(&ddata, j * 4);
                    if b != 0 {
                        self.free_block(b)?;
                    }
                }
                self.free_block(ds)?;
            }
            self.free_block(d)?;
            inode.block[13] = 0;
        }
        let t = inode.block[14];
        if t != 0 {
            let data = self.read_block(t)?;
            for i in 0..p {
                let tdb = rd_u32(&data, i * 4);
                if tdb == 0 {
                    continue;
                }
                let tdata = self.read_block(tdb)?;
                for j in 0..p {
                    let tsb = rd_u32(&tdata, j * 4);
                    if tsb == 0 {
                        continue;
                    }
                    let sdata = self.read_block(tsb)?;
                    for k in 0..p {
                        let b = rd_u32(&sdata, k * 4);
                        if b != 0 {
                            self.free_block(b)?;
                        }
                    }
                    self.free_block(tsb)?;
                }
                self.free_block(tdb)?;
            }
            self.free_block(t)?;
            inode.block[14] = 0;
        }
        inode.size = 0;
        inode.sectors = 0;
        Ok(())
    }

    fn dir_blocks(&mut self, inode: &Inode) -> Result<Vec<u32>, String> {
        let n = inode.size.div_ceil(self.block_size as u64);
        let mut out = Vec::new();
        for i in 0..n {
            match self.inode_block(inode, i)? {
                Some(b) => out.push(b),
                None => return Err("directory has a hole".to_string()),
            }
        }
        Ok(out)
    }

    /// Finds a directory entry; returns (block, offset, inode, file type).
    fn dir_find(
        &mut self,
        dir: u32,
        name: &[u8],
    ) -> Result<Option<(u32, usize, u32, u8)>, String> {
        let inode = self.read_inode(dir)?;
        if inode.mode & S_IFMT != S_IFDIR {
            return Err(format!("inode {dir} is not a directory"));
        }
        let bs = self.block_size as usize;
        for b in self.dir_blocks(&inode)? {
            let data = self.read_block(b)?;
            let mut off = 0usize;
            while off + 8 <= bs {
                let ino = rd_u32(&data, off);
                let rec = rd_u16(&data, off + 4) as usize;
                if rec < 8 || off + rec > bs {
                    break;
                }
                let nl = data[off + 6] as usize;
                if ino != 0
                    && nl == name.len()
                    && nl + 8 <= rec
                    && &data[off + 8..off + 8 + nl] == name
                {
                    return Ok(Some((b, off, ino, data[off + 7])));
                }
                off += rec;
            }
        }
        Ok(None)
    }

    fn dir_set_ftype(&mut self, block: u32, off: usize, ftype: u8) -> Result<(), String> {
        let mut data = self.read_block(block)?;
        data[off + 7] = ftype;
        self.write_block(block, &data)
    }

    fn dir_add(&mut self, dir: u32, name: &[u8], child: u32, ftype: u8) -> Result<(), String> {
        if name.len() > 255 {
            return Err(format!("file name too long: {} bytes", name.len()));
        }
        let mut inode = self.read_inode(dir)?;
        if inode.mode & S_IFMT != S_IFDIR {
            return Err(format!("inode {dir} is not a directory"));
        }
        let need = (8 + name.len() + 3) & !3;
        let bs = self.block_size as usize;
        for b in self.dir_blocks(&inode)? {
            let mut data = self.read_block(b)?;
            let mut off = 0usize;
            while off + 8 <= bs {
                let ino = rd_u32(&data, off);
                let rec = rd_u16(&data, off + 4) as usize;
                if rec < 8 || off + rec > bs {
                    return Err(format!("directory {dir} is corrupt at offset {off}"));
                }
                let used = if ino == 0 { 8 } else { (8 + data[off + 6] as usize + 3) & !3 };
                if ino == 0 && rec >= need {
                    // Reuse the free entry, splitting off the remainder when
                    // it can hold a valid (>= 8 byte) empty entry.
                    put_u32(&mut data, off, child);
                    let first = if rec - need >= 8 { need } else { rec };
                    put_u16(&mut data, off + 4, first as u16);
                    data[off + 6] = name.len() as u8;
                    data[off + 7] = ftype;
                    data[off + 8..off + 8 + name.len()].copy_from_slice(name);
                    if rec > first {
                        put_u32(&mut data, off + first, 0);
                        put_u16(&mut data, off + first + 4, (rec - first) as u16);
                        data[off + first + 6] = 0;
                        data[off + first + 7] = 0;
                    }
                    self.write_block(b, &data)?;
                    inode.time = now_secs();
                    return self.write_inode(dir, &inode);
                }
                if ino != 0 && rec >= used + need {
                    put_u16(&mut data, off + 4, used as u16);
                    let noff = off + used;
                    put_u32(&mut data, noff, child);
                    put_u16(&mut data, noff + 4, (rec - used) as u16);
                    data[noff + 6] = name.len() as u8;
                    data[noff + 7] = ftype;
                    data[noff + 8..noff + 8 + name.len()].copy_from_slice(name);
                    self.write_block(b, &data)?;
                    inode.time = now_secs();
                    return self.write_inode(dir, &inode);
                }
                off += rec;
            }
        }
        // No room: append a fresh directory block.
        let index = inode.size / self.block_size as u64;
        let b = self.inode_block_alloc(&mut inode, index)?;
        let mut data = vec![0u8; bs];
        put_u32(&mut data, 0, child);
        put_u16(&mut data, 4, bs as u16);
        data[6] = name.len() as u8;
        data[7] = ftype;
        data[8..8 + name.len()].copy_from_slice(name);
        self.write_block(b, &data)?;
        inode.size += self.block_size as u64;
        inode.time = now_secs();
        self.write_inode(dir, &inode)
    }

    /// Resolves the parent directory of `path`, creating missing components.
    /// Returns the parent inode and the final name.
    fn resolve_parent(&mut self, path: &str) -> Result<(u32, Vec<u8>), String> {
        if !path.starts_with('/') {
            return Err(format!("guest path must be absolute: {path}"));
        }
        let comps: Vec<&str> = path.split('/').filter(|c| !c.is_empty()).collect();
        if comps.is_empty() {
            return Err(format!("invalid guest path: {path}"));
        }
        let mut cur = ROOT_INO;
        for (i, c) in comps[..comps.len() - 1].iter().enumerate() {
            if *c == "." || *c == ".." {
                return Err(format!("unsupported path component in {path}"));
            }
            let name = c.as_bytes();
            match self.dir_find(cur, name)? {
                Some((_, _, ino, ft)) => {
                    if ft != FT_DIR {
                        return Err(format!("/{} is not a directory", comps[..=i].join("/")));
                    }
                    cur = ino;
                }
                None => {
                    let ino = self.alloc_inode(true)?;
                    let mut inode = Inode {
                        mode: S_IFDIR | 0o755,
                        size: self.block_size as u64,
                        time: now_secs(),
                        links: 2,
                        ..Default::default()
                    };
                    let b = self.inode_block_alloc(&mut inode, 0)?;
                    let bs = self.block_size as usize;
                    let mut data = vec![0u8; bs];
                    put_u32(&mut data, 0, ino);
                    put_u16(&mut data, 4, 12);
                    data[6] = 1;
                    data[7] = FT_DIR;
                    data[8] = b'.';
                    put_u32(&mut data, 12, cur);
                    put_u16(&mut data, 16, bs as u16 - 12);
                    data[18] = 2;
                    data[19] = FT_DIR;
                    data[20] = b'.';
                    data[21] = b'.';
                    self.write_block(b, &data)?;
                    self.write_inode(ino, &inode)?;
                    self.dir_add(cur, name, ino, FT_DIR)?;
                    let mut parent = self.read_inode(cur)?;
                    parent.links = parent.links.wrapping_add(1);
                    self.write_inode(cur, &parent)?;
                    cur = ino;
                }
            }
        }
        let name = comps[comps.len() - 1].as_bytes().to_vec();
        if name.len() > 255 {
            return Err(format!("file name too long: {} bytes", name.len()));
        }
        Ok((cur, name))
    }
}


// ---------------------------------------------------------------------------
// Public in-place helpers
// ---------------------------------------------------------------------------

/// Replaces (or creates) `guest_path` with a regular file holding `data`.
/// Missing parent directories are created. Allocates direct/single/double/
/// triple indirect blocks as needed and keeps bitmaps and counts exact.
pub fn write_file(img: &Path, guest_path: &str, data: &[u8], mode: u32) -> Result<(), String> {
    let mut fs = Img::open(img, true)?;
    let (parent, name) = fs.resolve_parent(guest_path)?;
    let ino = match fs.dir_find(parent, &name)? {
        Some((blk, off, ino, ft)) => {
            let mut inode = fs.read_inode(ino)?;
            if inode.mode & S_IFMT == S_IFDIR {
                return Err(format!("{guest_path} is a directory"));
            }
            fs.truncate_inode(&mut inode)?;
            fs.write_inode(ino, &inode)?;
            if ft != FT_REG {
                fs.dir_set_ftype(blk, off, FT_REG)?;
            }
            ino
        }
        None => {
            let ino = fs.alloc_inode(false)?;
            fs.dir_add(parent, &name, ino, FT_REG)?;
            ino
        }
    };
    let mut inode = fs.read_inode(ino)?;
    inode.mode = S_IFREG | (mode & 0o7777) as u16;
    inode.size = data.len() as u64;
    inode.time = now_secs();
    inode.links = 1;
    let bs = fs.block_size as usize;
    for (i, chunk) in data.chunks(bs).enumerate() {
        let b = fs.inode_block_alloc(&mut inode, i as u64)?;
        let mut block = vec![0u8; bs];
        block[..chunk.len()].copy_from_slice(chunk);
        fs.write_block(b, &block)?;
    }
    fs.write_inode(ino, &inode)?;
    fs.sync()
}

/// Replaces (or creates) `link_path` with a symlink to `target`. Fast
/// symlinks are used for targets shorter than 60 bytes, one data block
/// otherwise.
pub fn symlink(img: &Path, link_path: &str, target: &str) -> Result<(), String> {
    let mut fs = Img::open(img, true)?;
    let (parent, name) = fs.resolve_parent(link_path)?;
    let ino = match fs.dir_find(parent, &name)? {
        Some((blk, off, ino, ft)) => {
            let mut inode = fs.read_inode(ino)?;
            if inode.mode & S_IFMT == S_IFDIR {
                return Err(format!("{link_path} is a directory"));
            }
            fs.truncate_inode(&mut inode)?;
            fs.write_inode(ino, &inode)?;
            if ft != FT_LNK {
                fs.dir_set_ftype(blk, off, FT_LNK)?;
            }
            ino
        }
        None => {
            let ino = fs.alloc_inode(false)?;
            fs.dir_add(parent, &name, ino, FT_LNK)?;
            ino
        }
    };
    let mut inode = fs.read_inode(ino)?;
    inode.mode = S_IFLNK | 0o777;
    inode.size = target.len() as u64;
    inode.time = now_secs();
    inode.links = 1;
    let bytes = target.as_bytes();
    if bytes.len() < 60 {
        for (i, c) in bytes.chunks(4).enumerate() {
            let mut w = [0u8; 4];
            w[..c.len()].copy_from_slice(c);
            inode.block[i] = u32::from_le_bytes(w);
        }
    } else {
        let b = fs.inode_block_alloc(&mut inode, 0)?;
        let mut block = vec![0u8; fs.block_size as usize];
        block[..bytes.len()].copy_from_slice(bytes);
        fs.write_block(b, &block)?;
    }
    fs.write_inode(ino, &inode)?;
    fs.sync()
}

/// Grows the ext4 filesystem in `path` to `new_bytes` (rounded up to a
/// block). Shrinking is refused. New block groups are initialized with the
/// same layout `create_image` uses, reusing the reserved GDT area.
pub fn grow_image(path: &Path, new_bytes: u64) -> Result<(), String> {
    let mut fs = Img::open(path, true)?;
    if rd_u32(&fs.sb, 232) != 0 {
        return Err("filesystem has orphan inodes; run repair --fsck first".to_string());
    }
    let bs = fs.block_size as u64;
    let new_blocks64 = new_bytes.div_ceil(bs);
    if new_blocks64 > u32::MAX as u64 {
        return Err(format!("image too large: {new_blocks64} blocks"));
    }
    let new_blocks = new_blocks64 as u32;
    if new_blocks <= fs.total_blocks {
        return Err("cannot shrink ext4 filesystem".to_string());
    }
    let old_blocks = fs.total_blocks;
    let old_groups = fs.groups;
    let new_groups = (new_blocks - fs.first_data_block).div_ceil(fs.blocks_per_group);
    let old_gdt = fs.gdt_blocks;
    let new_gdt = (new_groups as u64 * fs.desc_size as u64).div_ceil(fs.block_size as u64) as u32;
    // The reserved GDT area is whatever sits between the primary GDT and
    // group 0's block bitmap.
    let reserve = fs
        .bg_block_bitmap(0)
        .saturating_sub(fs.first_data_block + 1 + old_gdt);
    let resize_inode = rd_u32(&fs.sb, 92) & COMPAT_RESIZE_INODE != 0;
    if new_gdt > old_gdt {
        if !resize_inode {
            return Err("not enough reserved GDT blocks to grow the filesystem".to_string());
        }
        if new_gdt > old_gdt + reserve {
            return Err(format!(
                "not enough reserved GDT blocks for {new_groups} groups (need {}, have {})",
                new_gdt,
                old_gdt + reserve
            ));
        }
        for g in 0..old_groups {
            if has_super(g) && fs.bg_block_bitmap(g) < fs.group_start(g) + 1 + new_gdt {
                return Err(format!(
                    "group {g} has no room for the extended group descriptors"
                ));
            }
        }
    }
    let reserve_new = reserve - (new_gdt - old_gdt);
    let old_inodes = fs.inodes_count;
    let old_rblocks = rd_u32(&fs.sb, 8);
    let was_longer = fs
        .file
        .metadata()
        .map_err(|e| format!("cannot stat image: {e}"))?
        .len()
        > old_blocks as u64 * bs;
    // Validate the metadata layout of every new group before resizing the
    // file: a failed grow must leave the image untouched.
    let itb = fs.inodes_per_group * fs.inode_size / fs.block_size;
    for g in old_groups..new_groups {
        let big = new_blocks
            .saturating_sub(fs.group_start(g))
            .min(fs.blocks_per_group);
        let prefix = if has_super(g) {
            1 + new_gdt + reserve_new
        } else {
            0
        };
        let meta = prefix + 2 + itb;
        if big < meta {
            return Err(format!(
                "image too small for group {g} metadata ({big} blocks, need {meta})"
            ));
        }
    }
    fs.file
        .set_len(new_blocks as u64 * bs)
        .map_err(|e| format!("cannot resize image: {e}"))?;

    // The old last group may have grown: clear the padding bits that are now
    // real blocks.
    let gl = old_groups - 1;
    let last_start = fs.group_start(gl);
    let old_big = (old_blocks - last_start).min(fs.blocks_per_group);
    let new_big = (new_blocks - last_start).min(fs.blocks_per_group);
    if new_big > old_big {
        let bb = fs.bg_block_bitmap(gl);
        let mut bm = fs.read_block(bb)?;
        for i in old_big as usize..new_big as usize {
            clear_bit(&mut bm, i);
        }
        fs.write_block(bb, &bm)?;
    }

    // Switch the in-memory geometry to the new size.
    fs.total_blocks = new_blocks;
    fs.groups = new_groups;
    fs.gdt_blocks = new_gdt;
    fs.gdt.resize(new_gdt as usize * fs.block_size as usize, 0);
    fs.inodes_count = old_inodes + (new_groups - old_groups) * fs.inodes_per_group;

    for g in old_groups..new_groups {
        let start = fs.group_start(g);
        let big = fs.blocks_in_group(g);
        let prefix = if has_super(g) {
            1 + new_gdt + reserve_new
        } else {
            0
        };
        let bb = start + prefix;
        let ib = bb + 1;
        let it = ib + 1;
        let meta = prefix + 2 + itb;
        if big < meta {
            return Err(format!(
                "image too small for group {g} metadata ({big} blocks, need {meta})"
            ));
        }
        let mut bm = vec![0u8; fs.block_size as usize];
        for i in 0..meta as usize {
            set_bit(&mut bm, i);
        }
        for i in big as usize..fs.block_size as usize * 8 {
            set_bit(&mut bm, i);
        }
        fs.write_block(bb, &bm)?;
        let mut im = vec![0u8; fs.block_size as usize];
        for i in fs.inodes_per_group as usize..fs.block_size as usize * 8 {
            set_bit(&mut im, i);
        }
        fs.write_block(ib, &im)?;
        if was_longer {
            let per = (65536 / fs.block_size).max(1);
            let zero = vec![0u8; 65536];
            let mut left = itb;
            let mut b = it;
            while left > 0 {
                let n = left.min(per);
                fs.file
                    .write_all_at(&zero[..n as usize * fs.block_size as usize], b as u64 * bs)
                    .map_err(|e| format!("cannot zero inode table: {e}"))?;
                b += n;
                left -= n;
            }
        }
        let d = fs.gd_off(g);
        put_u32(&mut fs.gdt, d, bb);
        put_u32(&mut fs.gdt, d + 4, ib);
        put_u32(&mut fs.gdt, d + 8, it);
    }

    // Rebuild the resize inode when the descriptor table or backup list grew.
    if resize_inode && (new_gdt != old_gdt || new_groups != old_groups) {
        fs.rebuild_resize_inode(reserve_new)?;
    }

    put_u32(&mut fs.sb, 0, fs.inodes_count);
    put_u32(&mut fs.sb, 4, new_blocks);
    put_u16(&mut fs.sb, 206, reserve_new as u16);
    let mut free_b = 0u64;
    let mut free_i = 0u64;
    for g in 0..new_groups {
        let big = fs.blocks_in_group(g) as usize;
        let bb = fs.bg_block_bitmap(g);
        let bm = fs.read_block(bb)?;
        let mut used = 0u64;
        for i in 0..big {
            if bit(&bm, i) {
                used += 1;
            }
        }
        let free = big as u64 - used;
        fs.set_bg_free_blocks(g, free as u16);
        free_b += free;
        let ib = fs.bg_inode_bitmap(g);
        let im = fs.read_block(ib)?;
        let ing = fs.inodes_in_group(g) as usize;
        let mut usedi = 0u64;
        for i in 0..ing {
            if bit(&im, i) {
                usedi += 1;
            }
        }
        let freei = ing as u64 - usedi;
        fs.set_bg_free_inodes(g, freei as u16);
        free_i += freei;
    }
    put_u32(&mut fs.sb, 12, free_b as u32);
    put_u32(&mut fs.sb, 16, free_i as u32);
    // resize2fs keeps the reserved-block ratio, scaling it with the size.
    let new_r = ((old_rblocks as u64 * new_blocks as u64) / old_blocks as u64)
        .min(free_b) as u32;
    put_u32(&mut fs.sb, 8, new_r);

    // Primary GDT and superblock.
    let gdt_start = fs.first_data_block + 1;
    for i in 0..new_gdt {
        let off = i as usize * fs.block_size as usize;
        let chunk = fs.gdt[off..off + fs.block_size as usize].to_vec();
        fs.write_block(gdt_start + i, &chunk)?;
    }
    fs.file
        .write_all_at(&fs.sb, 1024)
        .map_err(|e| format!("cannot write superblock: {e}"))?;

    // Refresh every backup superblock and GDT copy.
    for g in 1..new_groups {
        if !has_super(g) {
            continue;
        }
        let start = fs.group_start(g);
        let mut bsb = fs.sb;
        put_u16(&mut bsb, 90, g as u16);
        put_u16(&mut bsb, 58, 0);
        fs.file
            .write_all_at(&bsb, start as u64 * bs)
            .map_err(|e| format!("cannot write backup superblock: {e}"))?;
        for i in 0..new_gdt {
            let off = i as usize * fs.block_size as usize;
            let chunk = fs.gdt[off..off + fs.block_size as usize].to_vec();
            fs.file
                .write_all_at(&chunk, (start as u64 + 1 + i as u64) * bs)
                .map_err(|e| format!("cannot write backup group descriptors: {e}"))?;
        }
    }
    fs.file
        .sync_all()
        .map_err(|e| format!("cannot flush image: {e}"))
}

impl Img {
    /// Rebuilds inode 7 after a GDT change, mirroring e2fsprogs'
    /// `ext2fs_create_resize_inode` (see res_gdt.c).
    fn rebuild_resize_inode(&mut self, reserve_new: u32) -> Result<(), String> {
        let apb = self.ptrs() as usize;
        let bs = self.block_size as usize;
        let mut inode = self.read_inode(7)?;
        let dindir = inode.block[13];
        if dindir == 0 {
            return Ok(());
        }
        self.write_block(dindir, &vec![0u8; bs])?;
        let backups = backup_groups(self.groups);
        let mut dind = vec![0u8; bs];
        let mut sectors = 8u32; // the double indirect block itself
        for rsv in 0..reserve_new {
            let gdt_off = (self.gdt_blocks + rsv) as usize % apb;
            let gdt_blk = self.first_data_block + 1 + self.gdt_blocks + rsv;
            put_u32(&mut dind, gdt_off * 4, gdt_blk);
            let mut ind = vec![0u8; bs];
            for (i, grp) in backups.iter().enumerate() {
                put_u32(&mut ind, i * 4, gdt_blk + grp * self.blocks_per_group);
            }
            self.write_block(gdt_blk, &ind)?;
            sectors += 8 * (1 + backups.len() as u32);
        }
        self.write_block(dindir, &dind)?;
        inode.sectors = sectors;
        inode.size = ((apb * apb + apb + NDIR_BLOCKS as usize) * bs) as u64;
        self.write_inode(7, &inode)
    }
}

/// Upper bound on the findings retained from one check, so a corrupt image
/// cannot exhaust memory by producing millions of diagnostics.
const MAX_FINDINGS: usize = 1000;

/// Bounded finding collector: keeps at most `MAX_FINDINGS` lines and counts
/// the rest so the caller can report how many were dropped.
struct Findings {
    items: Vec<String>,
    dropped: usize,
}

impl Findings {
    fn new() -> Findings {
        Findings {
            items: Vec::new(),
            dropped: 0,
        }
    }

    fn push(&mut self, finding: String) {
        if self.items.len() < MAX_FINDINGS {
            self.items.push(finding);
        } else {
            self.dropped += 1;
        }
    }

    fn finish(mut self) -> Vec<String> {
        if self.dropped > 0 {
            self.items
                .push(format!("… truncated: {} more findings", self.dropped));
        }
        self.items
    }
}

/// Validates the superblock and the allocation bitmaps, and optionally
/// repairs the free counts, padding bits and clean-state flags. Warnings
/// about directory entries and link counts are reported but never changed.
pub fn check_image(img: &Path, fix: bool) -> Result<Vec<String>, String> {
    let mut fs = Img::open(img, fix)?;
    let mut findings = Findings::new();
    let bs = fs.block_size as usize;
    let mut free_b = 0u64;
    let mut free_i = 0u64;
    for g in 0..fs.groups {
        let big = fs.blocks_in_group(g) as usize;
        let bmb = fs.bg_block_bitmap(g);
        let imb = fs.bg_inode_bitmap(g);
        let itb = fs.bg_inode_table(g);
        let itb_blocks = fs.inodes_per_group * fs.inode_size / fs.block_size;
        let mut bad = false;
        for (label, blk) in [("block bitmap", bmb), ("inode bitmap", imb)] {
            if blk == 0 || blk >= fs.total_blocks {
                findings.push(format!("Group {g}: {label} block {blk} is out of range"));
                bad = true;
            }
        }
        if itb == 0 || itb.saturating_add(itb_blocks) > fs.total_blocks {
            findings.push(format!("Group {g}: inode table block {itb} is out of range"));
            bad = true;
        }
        if bad {
            continue;
        }
        let mut bm = fs.read_block(bmb)?;
        let mut used = 0u64;
        for i in 0..big {
            if bit(&bm, i) {
                used += 1;
            }
        }
        let counted = big as u64 - used;
        free_b += counted;
        let recorded = fs.bg_free_blocks(g) as u64;
        if recorded != counted {
            findings.push(format!(
                "Group {g}: free blocks count wrong ({recorded}, counted={counted})"
            ));
            if fix {
                fs.set_bg_free_blocks(g, counted as u16);
            }
        }
        let mut tail = false;
        for i in big..bs * 8 {
            if !bit(&bm, i) {
                set_bit(&mut bm, i);
                tail = true;
            }
        }
        if tail {
            findings.push(format!("Group {g}: block bitmap padding bits not set"));
            if fix {
                fs.write_block(bmb, &bm)?;
            }
        }

        let ing = fs.inodes_in_group(g) as usize;
        let mut im = fs.read_block(imb)?;
        let mut usedi = 0u64;
        for i in 0..ing {
            if bit(&im, i) {
                usedi += 1;
            }
        }
        let counted = ing as u64 - usedi;
        free_i += counted;
        let recorded = fs.bg_free_inodes(g) as u64;
        if recorded != counted {
            findings.push(format!(
                "Group {g}: free inodes count wrong ({recorded}, counted={counted})"
            ));
            if fix {
                fs.set_bg_free_inodes(g, counted as u16);
            }
        }
        let mut tail = false;
        for i in fs.inodes_per_group as usize..bs * 8 {
            if !bit(&im, i) {
                set_bit(&mut im, i);
                tail = true;
            }
        }
        if tail {
            findings.push(format!("Group {g}: inode bitmap padding bits not set"));
            if fix {
                fs.write_block(imb, &im)?;
            }
        }
    }

    let sfb = rd_u32(&fs.sb, 12) as u64;
    if sfb != free_b {
        findings.push(format!("Free blocks count wrong ({sfb}, counted={free_b})"));
        if fix {
            put_u32(&mut fs.sb, 12, free_b as u32);
            fs.sb_dirty = true;
        }
    }
    let sfi = rd_u32(&fs.sb, 16) as u64;
    if sfi != free_i {
        findings.push(format!("Free inodes count wrong ({sfi}, counted={free_i})"));
        if fix {
            put_u32(&mut fs.sb, 16, free_i as u32);
            fs.sb_dirty = true;
        }
    }
    let state = rd_u16(&fs.sb, 58);
    if state != EXT2_VALID_FS {
        findings.push(format!("Filesystem state is not clean (state={state:#x})"));
        if fix {
            put_u16(&mut fs.sb, 58, EXT2_VALID_FS);
            fs.sb_dirty = true;
        }
    }
    let orphan = rd_u32(&fs.sb, 232);
    if orphan != 0 {
        findings.push(format!("Orphan inode list is not empty (last orphan={orphan})"));
        if fix {
            put_u32(&mut fs.sb, 232, 0);
            fs.sb_dirty = true;
        }
    }
    if rd_u32(&fs.sb, 96) & INCOMPAT_RECOVER != 0 {
        findings.push("Filesystem needs journal recovery".to_string());
    }

    fs.check_dirs(&mut findings)?;
    if fix {
        fs.sync()?;
    }
    Ok(findings.finish())
}

impl Img {
    fn check_dirs(&mut self, findings: &mut Findings) -> Result<(), String> {
        let mut refs: HashMap<u32, u32> = HashMap::new();
        let mut visited: HashSet<u32> = HashSet::new();
        let mut stack = vec![ROOT_INO];
        let bs = self.block_size as usize;
        while let Some(d) = stack.pop() {
            if !visited.insert(d) {
                findings.push(format!("Directory inode {d} is referenced more than once"));
                continue;
            }
            let inode = match self.read_inode(d) {
                Ok(i) => i,
                Err(e) => {
                    findings.push(e);
                    continue;
                }
            };
            if inode.mode & S_IFMT != S_IFDIR {
                findings.push(format!("Inode {d} is referenced as a directory but is not one"));
                continue;
            }
            // Walk the blocks that are actually mapped instead of trusting
            // i_size: a corrupt size must not drive the loop, and a directory
            // with a hole is reported once and then abandoned.
            let recorded = inode.size.div_ceil(self.block_size as u64);
            let walk_limit = recorded.min(self.total_blocks as u64);
            let mut index = 0u64;
            let mut mapped = 0u64;
            while index < walk_limit {
                let b = match self.inode_block(&inode, index)? {
                    Some(b) => b,
                    None => {
                        findings.push(format!(
                            "Directory inode {d} has a hole at block {index} (recorded size {} bytes / {recorded} blocks, {mapped} mapped)",
                            inode.size
                        ));
                        break;
                    }
                };
                mapped += 1;
                let data = self.read_block(b)?;
                let mut off = 0usize;
                while off + 8 <= bs {
                    let ino = rd_u32(&data, off);
                    let rec = rd_u16(&data, off + 4) as usize;
                    let nl = data[off + 6] as usize;
                    if rec < 8 || rec % 4 != 0 || off + rec > bs {
                        findings.push(format!(
                            "Directory inode {d}: bad rec_len {rec} at offset {off}"
                        ));
                        break;
                    }
                    if ino != 0 {
                        if 8 + nl > rec {
                            findings.push(format!(
                                "Directory inode {d}: name_len {nl} exceeds rec_len {rec}"
                            ));
                        }
                        if off + 8 + nl > bs {
                            // The name runs past the block: treat it as a bad
                            // record instead of indexing out of bounds.
                            findings.push(format!(
                                "Directory inode {d}: name_len {nl} runs past the end of the block at offset {off}"
                            ));
                        }
                        if ino > self.inodes_count {
                            findings.push(format!(
                                "Directory inode {d}: entry points to invalid inode {ino}"
                            ));
                        } else {
                            *refs.entry(ino).or_insert(0) += 1;
                            let dot = is_dot_entry(&data, off, nl);
                            if data[off + 7] == FT_DIR && !dot {
                                stack.push(ino);
                            }
                        }
                    }
                    off += rec;
                }
                index += 1;
            }
            if index == walk_limit && walk_limit < recorded {
                findings.push(format!(
                    "Directory inode {d} recorded size {} bytes ({recorded} blocks) exceeds the filesystem block count; stopped after {mapped} mapped blocks",
                    inode.size
                ));
            } else if index == recorded && recorded <= self.total_blocks as u64 {
                // The recorded size is fully mapped: a further mapped block
                // means i_size is too small.
                if self.inode_block(&inode, recorded)?.is_some() {
                    findings.push(format!(
                        "Directory inode {d} maps a block at index {recorded} beyond its recorded size ({} bytes)",
                        inode.size
                    ));
                }
            }
        }
        for (&ino, &count) in refs.iter() {
            if ino < 2 || (3..=10).contains(&ino) {
                continue; // reserved inodes are not linked from directories
            }
            match self.read_inode(ino) {
                Ok(inode) => {
                    if inode.links as u32 != count {
                        findings.push(format!(
                            "Inode {ino} has link count {}, should be {count}",
                            inode.links
                        ));
                    }
                }
                Err(e) => findings.push(e),
            }
        }
        for g in 0..self.groups {
            let ing = self.inodes_in_group(g) as usize;
            self.load_ibitmap(g)?;
            let bm = self.ibm[g as usize].as_ref().unwrap().clone();
            for i in 0..ing {
                if !bit(&bm, i) {
                    continue;
                }
                let ino = g * self.inodes_per_group + i as u32 + 1;
                if ino <= 10 || refs.contains_key(&ino) {
                    continue;
                }
                if let Ok(inode) = self.read_inode(ino) {
                    if inode.links != 0 && inode.mode != 0 {
                        findings.push(format!(
                            "Inode {ino} is unreferenced but has link count {}",
                            inode.links
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

/// True when the directory entry at `off` is "." or "..". A name that runs
/// past the end of the block is never a dot entry (and must not panic).
fn is_dot_entry(data: &[u8], off: usize, nl: usize) -> bool {
    let start = off + 8;
    let end = match start.checked_add(nl) {
        Some(end) => end,
        None => return false,
    };
    if end > data.len() {
        return false;
    }
    (nl == 1 && data[start] == b'.') || (nl == 2 && &data[start..end] == b"..")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::path::PathBuf;

    fn get_u16(buf: &[u8], off: usize) -> u16 {
        u16::from_le_bytes([buf[off], buf[off + 1]])
    }

    fn get_u32(buf: &[u8], off: usize) -> u32 {
        u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
    }

    fn tmpdir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("uml4t-ext4-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn have(tool: &str) -> bool {
        !crate::util::which(tool).is_empty()
    }

    /// e2fsck -fn; returns (exit status, combined output).
    fn e2fsck(img: &Path) -> (i32, String) {
        let r = crate::util::run_capture(
            &[
                "e2fsck".to_string(),
                "-fn".to_string(),
                img.to_string_lossy().into_owned(),
            ],
            "",
        );
        (r.status, format!("{}{}", r.out, r.err))
    }

    fn assert_clean(img: &Path) {
        if !have("e2fsck") {
            return;
        }
        let (status, out) = e2fsck(img);
        assert_eq!(status, 0, "e2fsck failed:\n{out}");
    }

    fn read_super(img: &Path) -> [u8; 1024] {
        let f = File::open(img).unwrap();
        let mut sb = [0u8; 1024];
        f.read_exact_at(&mut sb, 1024).unwrap();
        sb
    }

    #[test]
    fn empty_image_superblock_and_fsck() {
        let dir = tmpdir("empty");
        let img = dir.join("empty.ext4");
        create_image(&img, 8 * 1024 * 1024, "uml4t-empty", None).unwrap();

        assert_eq!(std::fs::metadata(&img).unwrap().len(), 8 * 1024 * 1024);
        let sb = read_super(&img);
        assert_eq!(get_u16(&sb, 56), 0xef53, "magic");
        assert_eq!(get_u32(&sb, 0), 8192, "inodes");
        assert_eq!(get_u32(&sb, 4), 2048, "blocks");
        assert_eq!(get_u32(&sb, 8), 102, "reserved blocks (5%)");
        assert_eq!(get_u32(&sb, 20), 0, "first data block");
        assert_eq!(get_u32(&sb, 24), 2, "log block size");
        assert_eq!(get_u32(&sb, 32), 32768, "blocks per group");
        assert_eq!(get_u32(&sb, 40), 8192, "inodes per group");
        assert_eq!(get_u16(&sb, 58), 1, "state clean");
        assert_eq!(get_u16(&sb, 60), 1, "errors continue");
        assert_eq!(get_u32(&sb, 76), 1, "rev level");
        assert_eq!(get_u32(&sb, 84), 11, "first ino");
        assert_eq!(get_u16(&sb, 88), 128, "inode size");
        assert_eq!(get_u32(&sb, 96), INCOMPAT_FILETYPE, "incompat");
        assert_eq!(
            get_u32(&sb, 100),
            RO_COMPAT_SPARSE_SUPER | RO_COMPAT_LARGE_FILE | RO_COMPAT_HUGE_FILE,
            "ro compat"
        );
        // Super+GDT (34, including the reserved GDT area) + bitmaps (2) +
        // inode table (256) + root dir block + four lost+found blocks +
        // the resize inode's double indirect block.
        assert_eq!(get_u32(&sb, 12), 2048 - 292 - 1 - 4 - 1, "free blocks");
        assert_eq!(get_u32(&sb, 16), 8192 - 11, "free inodes");

        // Group descriptor table at block 1.
        let f = File::open(&img).unwrap();
        let mut gd = [0u8; 32];
        f.read_exact_at(&mut gd, BLOCK_SIZE).unwrap();
        assert_eq!(get_u32(&gd, 0), 34, "block bitmap");
        assert_eq!(get_u32(&gd, 4), 35, "inode bitmap");
        assert_eq!(get_u32(&gd, 8), 36, "inode table");
        assert_eq!(get_u16(&gd, 12), (2048 - 292 - 5 - 1) as u16, "bg free blocks");
        assert_eq!(get_u16(&gd, 14), 8181, "bg free inodes");
        assert_eq!(get_u16(&gd, 16), 2, "bg dirs (root + lost+found)");
        assert_clean(&img);
        std::fs::remove_dir_all(&dir).ok();
    }

    fn xorshift(state: &mut u64) -> u64 {
        let mut x = *state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *state = x;
        x
    }

    fn write_pattern(p: &Path, len: usize, seed: u64, zero_runs: bool) {
        let mut f = File::create(p).unwrap();
        let mut state = seed | 1;
        let mut left = len;
        let mut block = [0u8; 4096];
        let mut i = 0usize;
        while left > 0 {
            let n = left.min(4096);
            if zero_runs && i % 3 == 0 {
                block = [0u8; 4096];
            } else {
                for b in block.iter_mut() {
                    *b = xorshift(&mut state) as u8;
                }
            }
            f.write_all(&block[..n]).unwrap();
            left -= n;
            i += 1;
        }
    }

    fn debugfs(img: &Path, cmd: &str) -> String {
        let r = crate::util::run_capture(
            &[
                "debugfs".to_string(),
                "-R".to_string(),
                cmd.to_string(),
                img.to_string_lossy().into_owned(),
            ],
            "",
        );
        format!("{}{}", r.out, r.err)
    }

    fn debugfs_dump(img: &Path, guest: &str, out: &Path) -> bool {
        let r = crate::util::run_capture(
            &[
                "debugfs".to_string(),
                "-R".to_string(),
                format!("dump {guest} {}", out.display()),
                img.to_string_lossy().into_owned(),
            ],
            "",
        );
        r.ok() && out.exists()
    }

    #[test]
    fn tree_image_contents_and_fsck() {
        let dir = tmpdir("tree");
        let src = dir.join("src");
        std::fs::create_dir_all(src.join("dir with space/nested")).unwrap();
        std::fs::write(src.join("dir with space/nested/deep.txt"), b"deep\n").unwrap();
        std::fs::write(
            src.join("dir with space/naïve-ümlaut.txt"),
            "grüße\n".as_bytes(),
        )
        .unwrap();
        std::fs::write(src.join("empty.bin"), b"").unwrap();

        // 5 MiB file mixing random blocks and zero runs (holes).
        write_pattern(&src.join("big-mix.bin"), 5 * 1024 * 1024, 42, true);
        // Exact indirect-boundary sizes.
        for (name, blocks) in [
            ("exact12.bin", 12usize),
            ("exact13.bin", 13),
            ("blocks268.bin", 268),
            ("cross-single.bin", 12 + 1024 + 1),
        ] {
            write_pattern(&src.join(name), blocks * 4096, blocks as u64, false);
        }
        // 200 small files.
        for i in 0..200 {
            let body = format!("file {i}\n{}", "x".repeat(i));
            std::fs::write(src.join(format!("f{i:03}")), body.as_bytes()).unwrap();
        }
        let target59 = "b".repeat(59);
        std::os::unix::fs::symlink(&target59, src.join("sym59")).unwrap();
        let target60 = "a".repeat(60);
        std::os::unix::fs::symlink(&target60, src.join("sym60")).unwrap();
        let target200 = "d/".repeat(100);
        assert_eq!(target200.len(), 200);
        std::os::unix::fs::symlink(&target200, src.join("sym200")).unwrap();

        let img = dir.join("tree.ext4");
        create_image(&img, 64 * 1024 * 1024, "uml4t-tree", Some(&src)).unwrap();
        assert_clean(&img);

        if have("dumpe2fs") {
            let r = crate::util::run_capture(
                &[
                    "dumpe2fs".to_string(),
                    "-h".to_string(),
                    img.to_string_lossy().into_owned(),
                ],
                "",
            );
            let out = format!("{}{}", r.out, r.err);
            assert!(out.contains("Block count:              16384"), "{out}");
            assert!(out.contains("Inode count:              8192"), "{out}");
            assert!(out.contains("Block size:               4096"), "{out}");
            assert!(out.contains("Inode size:               128"), "{out}");
        }
        if !have("debugfs") {
            std::fs::remove_dir_all(&dir).ok();
            return;
        }

        let listing = debugfs(&img, "ls -l /");
        assert!(listing.contains("dir with space"), "{listing}");
        assert!(listing.contains("sym60"), "{listing}");

        // Byte-for-byte dumps of a sparse file and an indirect-block file.
        for name in ["big-mix.bin", "cross-single.bin", "exact12.bin", "blocks268.bin"] {
            let out = dir.join(format!("{name}.out"));
            assert!(debugfs_dump(&img, &format!("/{name}"), &out), "{name}");
            assert_eq!(
                std::fs::read(&out).unwrap(),
                std::fs::read(src.join(name)).unwrap(),
                "{name} differs"
            );
        }
        // Small file via cat.
        let cat = debugfs(&img, "cat /f199");
        assert!(cat.contains("file 199"), "{cat}");
        // 59-byte target is a fast symlink (no data block); 60 bytes and up
        // need a data block.
        let st59 = debugfs(&img, "stat /sym59");
        assert!(st59.contains("Fast link"), "{st59}");
        let st60 = debugfs(&img, "stat /sym60");
        assert!(st60.contains("Blockcount: 8"), "{st60}");
        for (name, target) in [("sym60", &target60), ("sym200", &target200)] {
            let out = dir.join(format!("{name}.out"));
            assert!(debugfs_dump(&img, &format!("/{name}"), &out));
            assert_eq!(std::fs::read(&out).unwrap(), target.as_bytes());
        }
        // 200 files all present.
        let root = debugfs(&img, "ls /");
        for i in 0..200 {
            assert!(root.contains(&format!("f{i:03}")), "missing f{i:03}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rounds_size_up_to_block() {
        let dir = tmpdir("round");
        let img = dir.join("round.ext4");
        create_image(&img, 8 * 1024 * 1024 + 1, "uml4t-round", None).unwrap();
        assert_eq!(
            std::fs::metadata(&img).unwrap().len(),
            8 * 1024 * 1024 + 4096
        );
        assert_clean(&img);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn inode_budget_error_is_clear() {
        let dir = tmpdir("inodes");
        let src = dir.join("src");
        std::fs::create_dir_all(&src).unwrap();
        // One 8 MiB image has 8192 inodes; create more files than that.
        for i in 0..8190 {
            std::fs::write(src.join(format!("f{i}")), b"x").unwrap();
        }
        let img = dir.join("too-many.ext4");
        let err = create_image(&img, 8 * 1024 * 1024, "uml4t-many", Some(&src)).unwrap_err();
        assert!(err.contains("inode budget exhausted"), "{err}");
        assert!(err.contains("need 8190 inodes"), "{err}");
        assert!(err.contains("8181 available"), "{err}");
        assert!(!img.exists(), "partial image left behind");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn grow_image_within_and_across_groups() {
        let dir = tmpdir("grow");
        let img = dir.join("g.ext4");
        create_image(&img, 8 * 1024 * 1024, "uml4t-grow", None).unwrap();
        assert_clean(&img);

        // Within group 0: just the tail of the group grows.
        grow_image(&img, 12 * 1024 * 1024).unwrap();
        assert_eq!(std::fs::metadata(&img).unwrap().len(), 12 * 1024 * 1024);
        assert_eq!(get_u32(&read_super(&img), 4), 3072);
        assert_clean(&img);

        // Across a group boundary: 136 MiB = 32768 + 2048 blocks.
        grow_image(&img, 136 * 1024 * 1024).unwrap();
        assert_eq!(std::fs::metadata(&img).unwrap().len(), 136 * 1024 * 1024);
        let sb = read_super(&img);
        assert_eq!(get_u32(&sb, 4), 34816, "block count");
        assert_eq!(get_u32(&sb, 0), 2 * 8192, "inode count");
        assert_clean(&img);
        if have("dumpe2fs") {
            let r = crate::util::run_capture(
                &[
                    "dumpe2fs".to_string(),
                    "-h".to_string(),
                    img.to_string_lossy().into_owned(),
                ],
                "",
            );
            let out = format!("{}{}", r.out, r.err);
            assert!(out.contains("Block count:              34816"), "{out}");
            assert!(out.contains("Inode count:              16384"), "{out}");
        }
        // Still sparse: only metadata is written, not 136 MiB.
        let meta = std::fs::metadata(&img).unwrap();
        assert!(
            meta.blocks() * 512 < 8 * 1024 * 1024,
            "allocated {} bytes",
            meta.blocks() * 512
        );
        // Growing backwards is refused.
        let err = grow_image(&img, 100 * 1024 * 1024).unwrap_err();
        assert!(err.contains("cannot shrink ext4 filesystem"), "{err}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn write_file_creates_replaces_and_nests() {
        let dir = tmpdir("writefile");
        let img = dir.join("w.ext4");
        create_image(&img, 16 * 1024 * 1024, "uml4t-w", None).unwrap();

        write_file(&img, "/hello.txt", b"hello\n", 0o644).unwrap();
        assert_clean(&img);

        // Overwrite with data that needs double indirect blocks
        // (12 direct + 1024 single indirect blocks are not enough).
        let big: Vec<u8> = (0..5 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
        write_file(&img, "/hello.txt", &big, 0o600).unwrap();
        assert_clean(&img);

        write_file(&img, "/etc/systemd/system/x.service", b"[Unit]\n", 0o644).unwrap();
        write_file(&img, "/empty", b"", 0o644).unwrap();
        assert_clean(&img);

        if have("debugfs") {
            let out = dir.join("out.bin");
            assert!(debugfs_dump(&img, "/hello.txt", &out));
            assert_eq!(std::fs::read(&out).unwrap(), big);
            let out2 = dir.join("out2");
            assert!(debugfs_dump(&img, "/etc/systemd/system/x.service", &out2));
            assert_eq!(std::fs::read(&out2).unwrap(), b"[Unit]\n");
            let st = debugfs(&img, "stat /hello.txt");
            assert!(st.contains("Mode:  0600"), "{st}");
            let empty = debugfs(&img, "stat /empty");
            assert!(empty.contains("Size: 0"), "{empty}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn replace_symlink_with_file_and_back() {
        let dir = tmpdir("resolv");
        let img = dir.join("r.ext4");
        create_image(&img, 8 * 1024 * 1024, "uml4t-r", None).unwrap();

        symlink(&img, "/etc/resolv.conf", "/run/systemd/resolve/stub-resolv.conf").unwrap();
        assert_clean(&img);
        write_file(&img, "/etc/resolv.conf", b"nameserver 1.1.1.1\n", 0o644).unwrap();
        assert_clean(&img);
        if have("debugfs") {
            let st = debugfs(&img, "stat /etc/resolv.conf");
            assert!(st.contains("Mode:  0644"), "{st}");
            assert!(!st.contains("Fast link"), "{st}");
        }
        // ... and a regular file back into a symlink.
        symlink(&img, "/etc/resolv.conf", "../run/resolv.conf").unwrap();
        assert_clean(&img);
        if have("debugfs") {
            let st = debugfs(&img, "stat /etc/resolv.conf");
            assert!(st.contains("Fast link"), "{st}");
        }
        // A long target needs a data block.
        let long = "x".repeat(80);
        symlink(&img, "/etc/long-link", &long).unwrap();
        assert_clean(&img);
        if have("debugfs") {
            let out = dir.join("link.out");
            assert!(debugfs_dump(&img, "/etc/long-link", &out));
            assert_eq!(std::fs::read(&out).unwrap(), long.as_bytes());
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn check_image_finds_and_fixes_drift() {
        let dir = tmpdir("check");
        let img = dir.join("c.ext4");
        create_image(&img, 8 * 1024 * 1024, "uml4t-c", None).unwrap();

        // Bump the superblock's free block count.
        let f = OpenOptions::new().write(true).open(&img).unwrap();
        let sb = read_super(&img);
        let bumped = get_u32(&sb, 12) + 3;
        f.write_all_at(&bumped.to_le_bytes(), 1024 + 12).unwrap();
        drop(f);

        let findings = check_image(&img, false).unwrap();
        assert!(
            findings
                .iter()
                .any(|l| l.starts_with("Free blocks count wrong")),
            "{findings:?}"
        );
        // fix=false must not modify the image.
        assert_eq!(get_u32(&read_super(&img), 12), bumped);

        let findings = check_image(&img, true).unwrap();
        assert!(
            findings
                .iter()
                .any(|l| l.starts_with("Free blocks count wrong")),
            "{findings:?}"
        );
        assert_eq!(get_u32(&read_super(&img), 12), bumped - 3);
        assert_clean(&img);

        // Clear a block bitmap padding bit beyond the end of the filesystem.
        let sb = read_super(&img);
        let total = get_u32(&sb, 4);
        let f = OpenOptions::new().read(true).write(true).open(&img).unwrap();
        let mut gd = [0u8; 32];
        f.read_exact_at(&mut gd, BLOCK_SIZE).unwrap();
        let bb = get_u32(&gd, 0) as u64 * BLOCK_SIZE;
        let mut bm = [0u8; 4096];
        f.read_exact_at(&mut bm, bb).unwrap();
        let bit_index = total as usize + 7;
        bm[bit_index / 8] &= !(1 << (bit_index % 8));
        f.write_all_at(&bm, bb).unwrap();
        drop(f);
        let findings = check_image(&img, false).unwrap();
        assert!(
            findings.iter().any(|l| l.contains("padding bits")),
            "{findings:?}"
        );
        let _ = check_image(&img, true).unwrap();
        assert_clean(&img);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn findings_are_capped() {
        let mut findings = Findings::new();
        for i in 0..MAX_FINDINGS + 5 {
            findings.push(format!("finding {i}"));
        }
        let out = findings.finish();
        assert_eq!(out.len(), MAX_FINDINGS + 1);
        assert_eq!(out[MAX_FINDINGS], "… truncated: 5 more findings");
    }

    /// A corrupt directory i_size must not drive an unbounded walk.
    #[test]
    fn check_image_bounded_on_corrupt_directory_size() {
        let dir = tmpdir("hugesize");
        let img = dir.join("h.ext4");
        create_image(&img, 8 * 1024 * 1024, "uml4t-huge", None).unwrap();
        // Root inode: group 0 inode table starts at block 36, inode 2 is
        // index 1. Set i_size to u64::MAX (low + high halves).
        let root_off = 36 * 4096 + 128;
        let f = OpenOptions::new().write(true).open(&img).unwrap();
        f.write_all_at(&u32::MAX.to_le_bytes(), root_off + 4).unwrap();
        f.write_all_at(&u32::MAX.to_le_bytes(), root_off + 108)
            .unwrap();
        drop(f);

        let start = std::time::Instant::now();
        let findings = check_image(&img, false).unwrap();
        let took = start.elapsed();
        assert!(took < std::time::Duration::from_secs(10), "took {took:?}");
        assert!(
            findings.len() <= MAX_FINDINGS + 1,
            "{} findings",
            findings.len()
        );
        assert!(
            findings.iter().any(|l| l.contains("has a hole at block 1")),
            "{findings:?}"
        );
        assert!(
            findings.iter().any(|l| l.contains("recorded size")),
            "{findings:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A record whose name starts past the end of the block is reported, not
    /// indexed out of bounds.
    #[test]
    fn check_image_survives_directory_record_name_past_block() {
        let dir = tmpdir("baddir");
        let img = dir.join("bad.ext4");
        create_image(&img, 8 * 1024 * 1024, "uml4t-baddir", None).unwrap();
        let root_off = 36 * 4096 + 128;
        let f = OpenOptions::new().read(true).write(true).open(&img).unwrap();
        let mut inode = [0u8; 128];
        f.read_exact_at(&mut inode, root_off).unwrap();
        let b0 = get_u32(&inode, 40);
        assert_ne!(b0, 0, "root has no data block");
        let mut data = [0u8; 4096];
        // "." record covering the block up to the final 8 bytes.
        put_u32(&mut data, 0, 2);
        put_u16(&mut data, 4, 4088);
        data[6] = 1;
        data[7] = FT_DIR;
        data[8] = b'.';
        // Final 8-byte record whose 2-byte name starts at the block end.
        put_u32(&mut data, 4088, 2);
        put_u16(&mut data, 4092, 8);
        data[4094] = 2;
        data[4095] = FT_DIR;
        f.write_all_at(&data, b0 as u64 * 4096).unwrap();
        drop(f);

        let findings = check_image(&img, false).unwrap();
        assert!(
            findings
                .iter()
                .any(|l| l.contains("runs past the end of the block")),
            "{findings:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn dot_entry_bounds_are_checked() {
        let mut data = [0u8; 32];
        data[8] = b'.';
        assert!(is_dot_entry(&data, 0, 1));
        data[9] = b'.';
        assert!(is_dot_entry(&data, 0, 2));
        assert!(!is_dot_entry(&data, 0, 3));
        let big = [0u8; 4096];
        assert!(!is_dot_entry(&big, 4088, 2));
        assert!(!is_dot_entry(&big, 4090, 8));
    }

    #[test]
    fn block_counts_use_checked_arithmetic() {
        let dir = tmpdir("blockcounts");
        let img = dir.join("b.ext4");
        create_image(&img, 8 * 1024 * 1024, "uml4t-blockcounts", None).unwrap();
        let mut fs = Img::open(&img, true).unwrap();

        // Underflow on allocation must not flip a bitmap bit.
        fs.set_bg_free_blocks(0, 0);
        let err = fs.alloc_block().unwrap_err();
        assert!(err.contains("underflow"), "{err}");

        // Overflow on free must not clear the bitmap bit.
        fs.set_bg_free_blocks(0, 100);
        let b = fs.alloc_block().unwrap();
        let g = (b - fs.first_data_block) / fs.blocks_per_group;
        let i = ((b - fs.first_data_block) % fs.blocks_per_group) as usize;
        fs.set_bg_free_blocks(g, u16::MAX);
        let err = fs.free_block(b).unwrap_err();
        assert!(err.contains("overflow"), "{err}");
        assert!(bit(fs.bbm[g as usize].as_ref().unwrap(), i));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A grow that does not fit the new groups' metadata must not resize the
    /// file.
    #[test]
    fn grow_image_layout_error_leaves_size_unchanged() {
        let dir = tmpdir("growfail");
        let img = dir.join("g.ext4");
        create_image(&img, 8 * 1024 * 1024, "uml4t-growfail", None).unwrap();
        let before = std::fs::metadata(&img).unwrap().len();
        // One block into group 1: far too small for its metadata.
        let err = grow_image(&img, 32769 * 4096).unwrap_err();
        assert!(err.contains("image too small for group 1 metadata"), "{err}");
        assert_eq!(std::fs::metadata(&img).unwrap().len(), before);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A source that shrinks between stat() and read must be an error, not a
    /// silent i_size/block mismatch.
    #[test]
    fn write_file_rejects_source_shorter_than_stat() {
        let dir = tmpdir("shortsrc");
        let img = dir.join("s.ext4");
        let mut fs = Fs::new(&img, 8 * 1024 * 1024, "uml4t-short").unwrap();
        let src = dir.join("src.bin");
        std::fs::write(&src, b"hello world").unwrap();
        let meta = std::fs::metadata(&src).unwrap();
        std::fs::write(&src, b"hi").unwrap();
        let ino = fs.alloc_inode(false).unwrap();
        let err = fs.write_file(&src, ino, &meta).unwrap_err();
        assert!(err.contains("changed size while reading"), "{err}");

        // The successful path stores the bytes actually read in i_size.
        std::fs::write(&src, b"hello world").unwrap();
        let meta = std::fs::metadata(&src).unwrap();
        fs.write_file(&src, ino, &meta).unwrap();
        fs.finish().unwrap();
        let mut im = Img::open(&img, false).unwrap();
        assert_eq!(im.read_inode(ino).unwrap().size, 11);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    #[ignore = "16 GiB sparse image; run manually"]
    fn gdt_extension_grow() {
        let dir = tmpdir("gdtgrow");
        let img = dir.join("big.ext4");
        let sixteen_g = 16u64 * 1024 * 1024 * 1024;
        create_image(&img, sixteen_g, "uml4t-big", None).unwrap();
        assert_clean(&img);
        // 129 groups need a second GDT block, taken from the reserved area.
        grow_image(&img, sixteen_g + 16 * 1024 * 1024).unwrap();
        let sb = read_super(&img);
        assert_eq!(get_u32(&sb, 4), 4198400, "block count");
        assert_clean(&img);
        if have("dumpe2fs") {
            let r = crate::util::run_capture(
                &[
                    "dumpe2fs".to_string(),
                    "-h".to_string(),
                    img.to_string_lossy().into_owned(),
                ],
                "",
            );
            let out = format!("{}{}", r.out, r.err);
            assert!(out.contains("Block count:              4198400"), "{out}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    #[ignore = "populates from ~/.uml4t/base/rootfs; run manually"]
    fn large_rootfs_image() {
        let home = std::env::var("HOME").unwrap_or_default();
        let src = PathBuf::from(format!("{home}/.uml4t/base/rootfs"));
        if !src.is_dir() {
            eprintln!("skipping: {} not found", src.display());
            return;
        }
        let dir = tmpdir("large");
        let img = dir.join("rootfs.ext4");
        let start = std::time::Instant::now();
        create_image(&img, 2 * 1024 * 1024 * 1024, "uml4t-large", Some(&src)).unwrap();
        let took = start.elapsed();
        let meta = std::fs::metadata(&img).unwrap();
        eprintln!(
            "large image: {} apparent, {} allocated, {:?}",
            meta.len(),
            meta.blocks() * 512,
            took
        );
        assert_clean(&img);
        std::fs::remove_dir_all(&dir).ok();
    }
}
