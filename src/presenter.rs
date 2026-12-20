//! Minimal X11 presenter for Termux:X11.
//!
//! Connects to the Termux:X11 unix socket, speaks the X11 connection setup
//! handshake and presents synthetic frames with PutImage while tracking
//! damage rectangles. Internal command:
//!
//! ```text
//! uml4t __presenter <x11-socket-path|:display> [--size WxH] [--fps N]
//!                   [--frames N] [--pattern]
//! ```
//!
//! Everything is std-only: the subset of the X11 wire protocol needed here
//! is small, so it is encoded and decoded directly.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// protocol constants
// ---------------------------------------------------------------------------

const X_PROTOCOL: u16 = 11;
const X_PROTOCOL_REVISION: u16 = 0;

const OP_CREATE_WINDOW: u8 = 1;
const OP_MAP_WINDOW: u8 = 8;
const OP_GET_INPUT_FOCUS: u8 = 43;
const OP_CREATE_GC: u8 = 55;
const OP_PUT_IMAGE: u8 = 72;
const OP_QUERY_EXTENSION: u8 = 98;

const INPUT_OUTPUT: u16 = 1;
const Z_PIXMAP: u8 = 2;

const CW_BACK_PIXEL: u32 = 1 << 1;
const CW_EVENT_MASK: u32 = 1 << 11;
const GC_FOREGROUND: u32 = 1 << 2;
const GC_BACKGROUND: u32 = 1 << 3;
const KEY_PRESS_MASK: u32 = 1 << 0;
const KEY_RELEASE_MASK: u32 = 1 << 1;
const BUTTON_PRESS_MASK: u32 = 1 << 2;
const BUTTON_RELEASE_MASK: u32 = 1 << 3;
const POINTER_MOTION_MASK: u32 = 1 << 6;
const EXPOSURE_MASK: u32 = 1 << 15;
const STRUCTURE_NOTIFY_MASK: u32 = 1 << 17;

/// Everything the viewer wants to receive: input for the virtio-input
/// backend plus the expose/configure events the presenter already handled.
const INPUT_EVENT_MASKS: u32 = KEY_PRESS_MASK
    | KEY_RELEASE_MASK
    | BUTTON_PRESS_MASK
    | BUTTON_RELEASE_MASK
    | POINTER_MOTION_MASK;

/// PutImage request header, in bytes.
const PUT_IMAGE_HEADER: usize = 24;
/// Nominal cap for a request without BIG-REQUESTS (the setup reply's
/// maximum-request-length is usually 65535 units = 262140 bytes).
pub const DEFAULT_MAX_REQUEST: usize = 256 * 1024;
/// Cap negotiated by the BIG-REQUESTS extension.
pub const BIG_MAX_REQUEST: usize = 4 * 1024 * 1024;

const FAMILY_WILD: u16 = 65535;

// ---------------------------------------------------------------------------
// small byte helpers
// ---------------------------------------------------------------------------

fn le16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

fn le32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn pad4(n: usize) -> usize {
    (4 - n % 4) % 4
}

/// Bounds-checked reader over a protocol buffer.
struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn u8(&mut self) -> Result<u8, String> {
        let v = *self
            .data
            .get(self.pos)
            .ok_or_else(|| "truncated X11 data".to_string())?;
        self.pos += 1;
        Ok(v)
    }

    fn u16(&mut self) -> Result<u16, String> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    /// Xauthority files store every length big-endian.
    fn u16_be(&mut self) -> Result<u16, String> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    fn u32(&mut self) -> Result<u32, String> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| "truncated X11 data".to_string())?;
        if end > self.data.len() {
            return Err("truncated X11 data".to_string());
        }
        let out = &self.data[self.pos..end];
        self.pos = end;
        Ok(out)
    }

    fn skip(&mut self, n: usize) -> Result<(), String> {
        self.take(n).map(|_| ())
    }

    fn skip_pad(&mut self, n: usize) -> Result<(), String> {
        self.skip(pad4(n))
    }
}

// ---------------------------------------------------------------------------
// damage tracking
// ---------------------------------------------------------------------------

/// Damage rectangles, coalesced on demand. Rectangles are `(x, y, w, h)`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Damage {
    rects: Vec<(u16, u16, u16, u16)>,
}

impl Damage {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.rects.is_empty()
    }

    pub fn len(&self) -> usize {
        self.rects.len()
    }

    /// Add a rectangle; empty rectangles are ignored.
    pub fn add(&mut self, x: u16, y: u16, w: u16, h: u16) {
        if w != 0 && h != 0 {
            self.rects.push((x, y, w, h));
        }
    }

    /// Coalesce overlapping or touching rectangles into their bounding box
    /// until the list is stable.
    pub fn merge(&mut self) {
        let mut rects = std::mem::take(&mut self.rects);
        let mut changed = true;
        while changed {
            changed = false;
            let mut out: Vec<(u16, u16, u16, u16)> = Vec::new();
            'next: for r in rects {
                for o in out.iter_mut() {
                    if touches(*o, r) {
                        *o = union(*o, r);
                        changed = true;
                        continue 'next;
                    }
                }
                out.push(r);
            }
            rects = out;
        }
        self.rects = rects;
    }

    /// Merge, return the rectangles and clear the list.
    pub fn take(&mut self) -> Vec<(u16, u16, u16, u16)> {
        self.merge();
        std::mem::take(&mut self.rects)
    }
}

fn x2(r: (u16, u16, u16, u16)) -> i64 {
    r.0 as i64 + r.2 as i64
}

fn y2(r: (u16, u16, u16, u16)) -> i64 {
    r.1 as i64 + r.3 as i64
}

fn touches(a: (u16, u16, u16, u16), b: (u16, u16, u16, u16)) -> bool {
    a.0 as i64 <= x2(b) && b.0 as i64 <= x2(a) && a.1 as i64 <= y2(b) && b.1 as i64 <= y2(a)
}

fn union(a: (u16, u16, u16, u16), b: (u16, u16, u16, u16)) -> (u16, u16, u16, u16) {
    let x0 = a.0.min(b.0) as u32;
    let y0 = a.1.min(b.1) as u32;
    let x1 = (x2(a).max(x2(b))).min(u16::MAX as i64) as u32;
    let y1 = (y2(a).max(y2(b))).min(u16::MAX as i64) as u32;
    (x0 as u16, y0 as u16, (x1 - x0) as u16, (y1 - y0) as u16)
}

// ---------------------------------------------------------------------------
// synthetic test pattern
// ---------------------------------------------------------------------------

/// Classic eight-bar palette (X11 pixel value: 0x00RRGGBB).
const BAR_COLORS: [u32; 8] = [
    0x00ff_ffff, // white
    0x00ff_ff00, // yellow
    0x0000_ffff, // cyan
    0x0000_ff00, // green
    0x00ff_00ff, // magenta
    0x00ff_0000, // red
    0x0000_00ff, // blue
    0x0000_0000, // black
];

fn bounce(t: u32, span: u32) -> u32 {
    if span == 0 {
        return 0;
    }
    let period = span * 2;
    let p = t % period;
    if p > span {
        period - p
    } else {
        p
    }
}

fn bar_color(x: u16, w: u16) -> u32 {
    if w == 0 {
        return 0;
    }
    BAR_COLORS[((x as u32 * 8) / w as u32).min(7) as usize]
}

fn square_pos(w: u16, h: u16, frame: u64) -> (u32, u32, u32) {
    let sq = (w.min(h) as u32 / 6).max(8);
    let span_x = (w as u32).saturating_sub(sq);
    let span_y = (h as u32).saturating_sub(sq);
    let f = frame as u32;
    (bounce(f.wrapping_mul(7), span_x), bounce(f.wrapping_mul(11), span_y), sq)
}

/// One pixel of the animated pattern: color bars plus a moving black square
/// and a white scale line. Deterministic in `frame`.
pub fn pattern_pixel(x: u16, y: u16, w: u16, h: u16, frame: u64) -> u32 {
    if w == 0 || h == 0 {
        return 0;
    }
    let (sx, sy, sq) = square_pos(w, h, frame);
    if (x as u32) >= sx && (x as u32) < sx + sq && (y as u32) >= sy && (y as u32) < sy + sq {
        return 0;
    }
    if h > 8 && y as u32 == (h as u32 * 3 / 4) {
        return 0x00ff_ffff;
    }
    bar_color(x, w)
}

/// One pixel of the static test pattern: border, color bars on the top half
/// and a grayscale ramp below.
pub fn static_pattern_pixel(x: u16, y: u16, w: u16, h: u16) -> u32 {
    if w == 0 || h == 0 {
        return 0;
    }
    if x < 2 || y < 2 || x as u32 + 2 >= w as u32 || y as u32 + 2 >= h as u32 {
        return 0x00ff_ffff;
    }
    if (y as u32) < h as u32 / 2 {
        return bar_color(x, w);
    }
    let span = w.saturating_sub(1).max(1) as u32;
    let g = (x as u32 * 255 / span).min(255);
    (g << 16) | (g << 8) | g
}

// ---------------------------------------------------------------------------
// PutImage encoding
// ---------------------------------------------------------------------------

/// Bytes in one row of ZPixmap data for `width` pixels.
pub fn row_bytes(width: u16, bpp: u8, scanline_pad: u8) -> usize {
    let bits = width as usize * bpp as usize;
    let pad = (scanline_pad as usize).max(8);
    let padded = ((bits + pad - 1) / pad) * pad;
    padded / 8
}

/// Split `height` rows into bands so that each PutImage request
/// (24-byte header + padded rows) fits in `max_request_bytes`.
pub fn plan_bands(
    width: u16,
    height: u16,
    bpp: u8,
    scanline_pad: u8,
    max_request_bytes: usize,
) -> Vec<(u16, u16)> {
    if width == 0 || height == 0 {
        return Vec::new();
    }
    let row = row_bytes(width, bpp, scanline_pad);
    if row == 0 {
        return Vec::new();
    }
    let fits = |rows: usize| {
        PUT_IMAGE_HEADER + ((rows * row + 3) & !3) <= max_request_bytes
    };
    let mut rows = max_request_bytes.saturating_sub(PUT_IMAGE_HEADER) / row;
    while rows > 1 && !fits(rows) {
        rows -= 1;
    }
    if rows == 0 || !fits(rows) {
        rows = 1;
    }
    rows = rows.min(height as usize);
    let mut out = Vec::new();
    let mut y = 0u16;
    while y < height {
        let n = ((height - y) as usize).min(rows) as u16;
        out.push((y, n));
        y += n;
    }
    out
}

/// Start a PutImage (ZPixmap) request whose image data is `data_padded` bytes
/// (already padded to a multiple of 4). Returns `None` when the request does
/// not fit the 16-bit length field and BIG-REQUESTS is unavailable.
fn put_image_prefix(
    drawable: u32,
    gc: u32,
    depth: u8,
    dst_x: i16,
    dst_y: i16,
    width: u16,
    height: u16,
    data_padded: usize,
    big: bool,
) -> Option<Vec<u8>> {
    let units = (PUT_IMAGE_HEADER + data_padded) / 4;
    let use_big = big && units > u16::MAX as usize;
    if !use_big && units > u16::MAX as usize {
        return None;
    }

    let mut out = Vec::with_capacity(PUT_IMAGE_HEADER + data_padded + if use_big { 4 } else { 0 });
    out.push(OP_PUT_IMAGE);
    out.push(Z_PIXMAP);
    if use_big {
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(&((units + 1) as u32).to_le_bytes());
    } else {
        out.extend_from_slice(&(units as u16).to_le_bytes());
    }
    out.extend_from_slice(&drawable.to_le_bytes());
    out.extend_from_slice(&gc.to_le_bytes());
    out.extend_from_slice(&width.to_le_bytes());
    out.extend_from_slice(&height.to_le_bytes());
    out.extend_from_slice(&dst_x.to_le_bytes());
    out.extend_from_slice(&dst_y.to_le_bytes());
    out.push(0); // left pad
    out.push(depth);
    out.extend_from_slice(&[0, 0]);
    Some(out)
}

/// Encode one PutImage (ZPixmap) request. `pixels` is row-major, `width`
/// pixels per row, in X11 pixel format (0x00RRGGBB).
///
/// With `big` and a request longer than 65535 4-byte units, the
/// BIG-REQUESTS encoding is used: the 16-bit length is zero and the real
/// length (including the 4-byte length word itself) follows it.
pub fn encode_put_image(
    drawable: u32,
    gc: u32,
    depth: u8,
    bpp: u8,
    scanline_pad: u8,
    dst_x: i16,
    dst_y: i16,
    width: u16,
    pixels: &[u32],
    big: bool,
) -> Vec<u8> {
    if width == 0 || pixels.is_empty() {
        return Vec::new();
    }
    let height = pixels.len() / width as usize;
    if height == 0 || height > u16::MAX as usize {
        return Vec::new();
    }
    let row = row_bytes(width, bpp, scanline_pad);
    let data_padded = (row * height + 3) & !3;
    let Some(mut out) = put_image_prefix(
        drawable,
        gc,
        depth,
        dst_x,
        dst_y,
        width,
        height as u16,
        data_padded,
        big,
    ) else {
        return Vec::new();
    };

    let bytes_per_pixel = ((bpp as usize) + 7) / 8;
    for row_i in 0..height {
        let start = out.len();
        for col in 0..width as usize {
            let le = pixels[row_i * width as usize + col].to_le_bytes();
            out.extend_from_slice(&le[..bytes_per_pixel.min(4)]);
        }
        while out.len() - start < row {
            out.push(0);
        }
    }
    while out.len() % 4 != 0 {
        out.push(0);
    }
    out
}

/// Encode one PutImage (ZPixmap) request from BGRA rows: the 32-bpp fast path
/// of [`encode_put_image`], which would otherwise turn every pixel into a
/// 0x00RRGGBB `u32` and expand it back to little-endian bytes.
///
/// `bgra` starts at the first row; rows are `stride` bytes apart and only the
/// first `width * 4` bytes of each are read. The X/alpha byte is written as 0,
/// exactly like the generic path, so the request bytes are identical for
/// every input (X ignores that byte for depth 24/32 visuals anyway).
pub fn encode_put_image_bgra(
    drawable: u32,
    gc: u32,
    depth: u8,
    bpp: u8,
    scanline_pad: u8,
    dst_x: i16,
    dst_y: i16,
    width: u16,
    height: u16,
    bgra: &[u8],
    stride: usize,
    big: bool,
) -> Vec<u8> {
    if width == 0 || height == 0 || bpp != 32 {
        return Vec::new();
    }
    // Validate the input before sizing the request: huge dimensions with a
    // tiny slice must not trigger a giant allocation in put_image_prefix.
    let px_bytes = width as usize * 4;
    let needed = match (height as usize - 1)
        .checked_mul(stride)
        .and_then(|n| n.checked_add(px_bytes))
    {
        Some(n) => n,
        None => return Vec::new(),
    };
    if bgra.len() < needed {
        return Vec::new();
    }
    let row = row_bytes(width, bpp, scanline_pad);
    let data_padded = (row * height as usize + 3) & !3;
    let Some(mut out) = put_image_prefix(
        drawable,
        gc,
        depth,
        dst_x,
        dst_y,
        width,
        height,
        data_padded,
        big,
    ) else {
        return Vec::new();
    };
    for row_i in 0..height as usize {
        let start = row_i * stride;
        let end = match start.checked_add(px_bytes) {
            Some(end) => end,
            None => return Vec::new(),
        };
        let Some(src) = bgra.get(start..end) else {
            return Vec::new();
        };
        let out_start = out.len();
        out.extend_from_slice(src);
        // The generic path encodes 0x00RRGGBB, i.e. a zero X/alpha byte.
        for px in out[out_start..].chunks_exact_mut(4) {
            px[3] = 0;
        }
        while out.len() - out_start < row {
            out.push(0);
        }
    }
    while out.len() % 4 != 0 {
        out.push(0);
    }
    out
}

// ---------------------------------------------------------------------------
// connection setup
// ---------------------------------------------------------------------------

/// X11 connection setup request. Byte order is little-endian ('l'), which is
/// also what the server answers in.
pub fn setup_request(auth_name: &[u8], auth_data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + auth_name.len() + auth_data.len() + 8);
    out.push(b'l');
    out.push(0);
    out.extend_from_slice(&X_PROTOCOL.to_le_bytes());
    out.extend_from_slice(&X_PROTOCOL_REVISION.to_le_bytes());
    out.extend_from_slice(&(auth_name.len() as u16).to_le_bytes());
    out.extend_from_slice(&(auth_data.len() as u16).to_le_bytes());
    out.extend_from_slice(&[0, 0]);
    out.extend_from_slice(auth_name);
    out.resize(out.len() + pad4(auth_name.len()), 0);
    out.extend_from_slice(auth_data);
    out.resize(out.len() + pad4(auth_data.len()), 0);
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PixmapFormat {
    pub depth: u8,
    pub bits_per_pixel: u8,
    pub scanline_pad: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Screen {
    pub root: u32,
    pub default_colormap: u32,
    pub white_pixel: u32,
    pub black_pixel: u32,
    pub width: u16,
    pub height: u16,
    pub root_visual: u32,
    pub root_depth: u8,
    /// Allowed depths, each with its visual ids.
    pub depths: Vec<(u8, Vec<u32>)>,
}

#[derive(Clone, Debug)]
pub struct Setup {
    #[allow(dead_code)] // parsed for completeness; only shown when debugging
    pub release: u32,
    pub resource_id_base: u32,
    pub resource_id_mask: u32,
    pub max_request_length: u16,
    pub image_byte_order: u8,
    #[allow(dead_code)] // parsed for completeness; only shown when debugging
    pub vendor: String,
    pub pixmap_formats: Vec<PixmapFormat>,
    pub screens: Vec<Screen>,
}

/// Parse the X11 connection setup reply (the full message, prefix included).
pub fn parse_setup_reply(buf: &[u8]) -> Result<Setup, String> {
    let mut r = Reader::new(buf);
    let success = r.u8()?;
    let reason_len = r.u8()? as usize;
    let _major = r.u16()?;
    let _minor = r.u16()?;
    let _extra = r.u16()?; // additional data length in 4-byte units
    if success == 0 {
        let reason = r.take(reason_len).unwrap_or_default();
        let reason = String::from_utf8_lossy(reason);
        return Err(format!("X11 connection refused: {reason}"));
    }
    let release = r.u32()?;
    let resource_id_base = r.u32()?;
    let resource_id_mask = r.u32()?;
    let _motion_buffer = r.u32()?;
    let vendor_len = r.u16()? as usize;
    let max_request_length = r.u16()?;
    let num_screens = r.u8()?;
    let num_formats = r.u8()?;
    let image_byte_order = r.u8()?;
    let _bitmap_bit_order = r.u8()?;
    let _bitmap_scanline_unit = r.u8()?;
    let _bitmap_scanline_pad = r.u8()?;
    let _min_keycode = r.u8()?;
    let _max_keycode = r.u8()?;
    r.u32()?; // unused

    let vendor = String::from_utf8_lossy(r.take(vendor_len)?).into_owned();
    r.skip_pad(vendor_len)?;

    let mut pixmap_formats = Vec::with_capacity(num_formats as usize);
    for _ in 0..num_formats {
        let depth = r.u8()?;
        let bits_per_pixel = r.u8()?;
        let scanline_pad = r.u8()?;
        r.skip(5)?;
        pixmap_formats.push(PixmapFormat {
            depth,
            bits_per_pixel,
            scanline_pad,
        });
    }

    let mut screens = Vec::with_capacity(num_screens as usize);
    for _ in 0..num_screens {
        let root = r.u32()?;
        let default_colormap = r.u32()?;
        let white_pixel = r.u32()?;
        let black_pixel = r.u32()?;
        let _input_mask = r.u32()?;
        let width = r.u16()?;
        let height = r.u16()?;
        let _mm_width = r.u16()?;
        let _mm_height = r.u16()?;
        let _min_maps = r.u16()?;
        let _max_maps = r.u16()?;
        let root_visual = r.u32()?;
        let _backing_store = r.u8()?;
        let _save_unders = r.u8()?;
        let root_depth = r.u8()?;
        let num_depths = r.u8()?;
        let mut depths = Vec::with_capacity(num_depths as usize);
        for _ in 0..num_depths {
            let depth = r.u8()?;
            r.skip(1)?;
            let num_visuals = r.u16()?;
            r.skip(4)?;
            let mut visuals = Vec::with_capacity(num_visuals as usize);
            for _ in 0..num_visuals {
                visuals.push(r.u32()?);
                r.skip(20)?; // class, bits, colormap entries, masks, pad
            }
            depths.push((depth, visuals));
        }
        screens.push(Screen {
            root,
            default_colormap,
            white_pixel,
            black_pixel,
            width,
            height,
            root_visual,
            root_depth,
            depths,
        });
    }

    Ok(Setup {
        release,
        resource_id_base,
        resource_id_mask,
        max_request_length,
        image_byte_order,
        vendor,
        pixmap_formats,
        screens,
    })
}

/// Pick the window depth/visual and the matching pixmap format. Prefers the
/// root depth when it is 24 or 32 bits, matching the screen.
fn choose_visual(screen: &Screen, formats: &[PixmapFormat]) -> (u8, u32, u8, u8) {
    let first_visual = |d: u8| -> Option<u32> {
        screen
            .depths
            .iter()
            .find(|(dd, v)| *dd == d && !v.is_empty())
            .map(|(_, v)| v[0])
    };
    let depth = if screen.root_depth == 24 || screen.root_depth == 32 {
        screen.root_depth
    } else if first_visual(24).is_some() {
        24
    } else if first_visual(32).is_some() {
        32
    } else {
        screen.root_depth
    };
    let visual = if depth == screen.root_depth {
        screen.root_visual
    } else {
        first_visual(depth).unwrap_or(screen.root_visual)
    };
    let format = formats.iter().find(|f| f.depth == depth);
    (
        depth,
        visual,
        format.map(|f| f.bits_per_pixel).unwrap_or(32),
        format.map(|f| f.scanline_pad).unwrap_or(32),
    )
}

// ---------------------------------------------------------------------------
// Xauthority
// ---------------------------------------------------------------------------

/// Find a MIT-MAGIC-COOKIE-1 entry for `display` in an Xauthority file.
/// Returns `(auth name, auth data)`.
pub fn parse_xauthority(data: &[u8], display: &str) -> Option<(Vec<u8>, Vec<u8>)> {
    let mut r = Reader::new(data);
    let mut fallback = None;
    loop {
        let family = match r.u16_be() {
            Ok(v) => v,
            Err(_) => return fallback,
        };
        let addr_len = match r.u16_be() {
            Ok(v) => v as usize,
            Err(_) => return fallback,
        };
        if r.take(addr_len).is_err() {
            return fallback;
        }
        let number_len = match r.u16_be() {
            Ok(v) => v as usize,
            Err(_) => return fallback,
        };
        let number = match r.take(number_len) {
            Ok(v) => v,
            Err(_) => return fallback,
        };
        let name_len = match r.u16_be() {
            Ok(v) => v as usize,
            Err(_) => return fallback,
        };
        let name = match r.take(name_len) {
            Ok(v) => v,
            Err(_) => return fallback,
        };
        let data_len = match r.u16_be() {
            Ok(v) => v as usize,
            Err(_) => return fallback,
        };
        let value = match r.take(data_len) {
            Ok(v) => v,
            Err(_) => return fallback,
        };
        if name != b"MIT-MAGIC-COOKIE-1" {
            continue;
        }
        if family == FAMILY_WILD || number == display.as_bytes() {
            return Some((name.to_vec(), value.to_vec()));
        }
        if fallback.is_none() {
            fallback = Some((name.to_vec(), value.to_vec()));
        }
    }
}

fn auth_for(display: Option<u32>) -> (Vec<u8>, Vec<u8>) {
    let Some(display) = display else {
        return (Vec::new(), Vec::new());
    };
    let path = std::env::var_os("XAUTHORITY")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".Xauthority")));
    let Some(path) = path else {
        return (Vec::new(), Vec::new());
    };
    let Ok(data) = std::fs::read(&path) else {
        return (Vec::new(), Vec::new());
    };
    parse_xauthority(&data, &display.to_string()).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// display / socket resolution (mirrors the helpers in x11.rs, which stay
// untouched; duplicated here only because they are private to that module)
// ---------------------------------------------------------------------------

fn parse_display(s: &str) -> Option<u32> {
    let s = s.strip_prefix(':').unwrap_or(s);
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u32>().ok()
}

fn socket_candidates(display: u32) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(p) = std::env::var_os("PREFIX") {
        dirs.push(PathBuf::from(p).join("tmp/.X11-unix"));
    }
    if let Some(t) = std::env::var_os("TMPDIR") {
        dirs.push(PathBuf::from(t).join(".X11-unix"));
    }
    dirs.push(PathBuf::from("/tmp/.X11-unix"));
    if let Some(h) = std::env::var_os("HOME") {
        dirs.push(PathBuf::from(h).join("../usr/tmp/.X11-unix"));
    }
    dirs.into_iter()
        .map(|d| d.join(format!("X{display}")))
        .collect()
}

fn resolve_target(target: &str) -> Result<(PathBuf, Option<u32>), String> {
    if let Some(display) = parse_display(target) {
        let candidates = socket_candidates(display);
        if let Some(path) = candidates.iter().find(|p| p.exists()) {
            return Ok((path.clone(), Some(display)));
        }
        let looked: Vec<String> = candidates.iter().map(|p| p.display().to_string()).collect();
        return Err(format!(
            "no X11 socket for display :{display} (looked in {})",
            looked.join(", ")
        ));
    }
    let path = PathBuf::from(target);
    let display = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_prefix('X'))
        .and_then(|n| n.parse::<u32>().ok());
    Ok((path, display))
}

// ---------------------------------------------------------------------------
// connection
// ---------------------------------------------------------------------------

struct Conn {
    stream: UnixStream,
    pending: Vec<u8>,
}

/// Length of the protocol message at the front of `buf`, when known.
fn message_len(buf: &[u8]) -> Option<usize> {
    let first = *buf.first()?;
    match first & 0x7f {
        0 => Some(32),
        1 => {
            if buf.len() < 8 {
                None
            } else {
                Some(32 + le32(buf, 4) as usize * 4)
            }
        }
        _ => Some(32),
    }
}

/// Write every byte to a possibly non-blocking socket. On `WouldBlock` the
/// remaining bytes are retried (a partial write resumes at the right offset),
/// so no data is ever dropped when the peer drains slowly.
fn write_all_retry(stream: &mut UnixStream, mut data: &[u8]) -> std::io::Result<()> {
    while !data.is_empty() {
        match stream.write(data) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "X11 write made no progress",
                ))
            }
            Ok(n) => data = &data[n..],
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                // The send buffer is full; give the peer a moment to drain.
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

impl Conn {
    fn new(stream: UnixStream) -> Self {
        Self {
            stream,
            pending: Vec::new(),
        }
    }

    fn write_all(&mut self, data: &[u8]) -> Result<(), String> {
        write_all_retry(&mut self.stream, data).map_err(|e| format!("X11 write failed: {e}"))
    }

    fn read_more(&mut self, blocking: bool) -> std::io::Result<bool> {
        let mut tmp = [0u8; 8192];
        loop {
            match self.stream.read(&mut tmp) {
                Ok(0) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "X11 connection closed",
                    ))
                }
                Ok(n) => {
                    self.pending.extend_from_slice(&tmp[..n]);
                    return Ok(true);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if blocking {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    return Ok(false);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    }

    /// Next complete protocol message, or `None` when non-blocking and no
    /// full message is buffered yet.
    fn next_message(&mut self, blocking: bool) -> std::io::Result<Option<Vec<u8>>> {
        loop {
            if let Some(len) = message_len(&self.pending) {
                if self.pending.len() >= len {
                    return Ok(Some(self.pending.drain(..len).collect()));
                }
            }
            if !self.read_more(blocking)? {
                return Ok(None);
            }
        }
    }

    /// Next reply, skipping events; errors abort.
    fn next_reply(&mut self) -> Result<Vec<u8>, String> {
        loop {
            let msg = self
                .next_message(true)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "X11 connection closed".to_string())?;
            match msg[0] & 0x7f {
                1 => return Ok(msg),
                0 => {
                    return Err(format!(
                        "X11 error {} (major {}, minor {}, resource 0x{:08x})",
                        msg[1],
                        msg[9],
                        msg[10],
                        le32(&msg, 4)
                    ))
                }
                _ => continue,
            }
        }
    }

    fn handshake(&mut self, auth_name: &[u8], auth_data: &[u8]) -> Result<Setup, String> {
        let req = setup_request(auth_name, auth_data);
        self.write_all(&req)?;
        // The setup reply prefix differs from a normal reply: the additional
        // data length is at offset 6 (after success/reason/major/minor).
        let mut prefix = [0u8; 8];
        self.stream
            .read_exact(&mut prefix)
            .map_err(|e| format!("X11 setup read failed: {e}"))?;
        let extra = le16(&prefix, 6) as usize * 4;
        let mut msg = prefix.to_vec();
        msg.resize(8 + extra, 0);
        if extra > 0 {
            self.stream
                .read_exact(&mut msg[8..])
                .map_err(|e| format!("X11 setup read failed: {e}"))?;
        }
        let setup = parse_setup_reply(&msg)?;
        if setup.screens.is_empty() {
            return Err("X11 server reported no screens".to_string());
        }
        if setup.image_byte_order != 0 {
            return Err("X11 server uses big-endian images (unsupported)".to_string());
        }
        Ok(setup)
    }

    /// QueryExtension; returns `(major opcode, first event, first error)`.
    fn query_extension(&mut self, name: &str) -> Result<Option<(u8, u8, u8)>, String> {
        let mut req = Vec::with_capacity(8 + name.len() + 4);
        req.push(OP_QUERY_EXTENSION);
        req.push(0);
        let units = (8 + name.len() + pad4(name.len())) / 4;
        req.extend_from_slice(&(units as u16).to_le_bytes());
        req.extend_from_slice(&(name.len() as u16).to_le_bytes());
        req.extend_from_slice(&[0, 0]);
        req.extend_from_slice(name.as_bytes());
        req.resize(units * 4, 0);
        self.write_all(&req)?;
        let rep = self.next_reply()?;
        if rep.len() < 12 || rep[8] == 0 {
            return Ok(None);
        }
        Ok(Some((rep[9], rep[10], rep[11])))
    }

    /// BigReqEnable; returns the maximum request length in 4-byte units.
    fn enable_big_requests(&mut self, opcode: u8) -> Result<u32, String> {
        self.write_all(&[opcode, 0, 1, 0])?;
        let rep = self.next_reply()?;
        if rep.len() < 12 {
            return Err("short BIG-REQUESTS reply".to_string());
        }
        Ok(le32(&rep, 8))
    }
}

// ---------------------------------------------------------------------------
// presenter / window
// ---------------------------------------------------------------------------

/// An X11 window with a GC, ready to receive PutImage frames.
///
/// Reusable low-level API: `connect` performs the setup handshake and creates
/// the window, `present` uploads one BGRA rectangle and `flush` round-trips to
/// make sure the server processed everything written so far.
pub struct Window {
    conn: Conn,
    setup: Setup,
    window: u32,
    gc: u32,
    depth: u8,
    bpp: u8,
    scanline_pad: u8,
    width: u16,
    height: u16,
    big: bool,
    max_request_bytes: usize,
    next_id: u32,
    /// Events consumed while waiting for a reply, replayed by `poll_events`.
    pending_events: Vec<XEvent>,
}

/// One parsed X11 event from the window's event stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum XEvent {
    Key { pressed: bool, keycode: u8 },
    Button { pressed: bool, button: u8, x: i16, y: i16 },
    Motion { x: i16, y: i16 },
    Expose { x: u16, y: u16, w: u16, h: u16 },
    Configure { w: u16, h: u16 },
    Other,
}

/// Parse one 32-byte X11 event (Core protocol, no extensions).
pub fn parse_x_event(ev: &[u8]) -> XEvent {
    if ev.len() < 32 {
        return XEvent::Other;
    }
    let x = le16(ev, 24) as i16;
    let y = le16(ev, 26) as i16;
    match ev[0] & 0x7f {
        2 => XEvent::Key { pressed: true, keycode: ev[1] },  // KeyPress
        3 => XEvent::Key { pressed: false, keycode: ev[1] }, // KeyRelease
        4 => XEvent::Button { pressed: true, button: ev[1], x, y },
        5 => XEvent::Button { pressed: false, button: ev[1], x, y },
        6 => XEvent::Motion { x, y }, // MotionNotify
        12 => XEvent::Expose {
            // Expose
            x: le16(ev, 8),
            y: le16(ev, 10),
            w: le16(ev, 12),
            h: le16(ev, 14),
        },
        22 => XEvent::Configure {
            // ConfigureNotify
            w: le16(ev, 12),
            h: le16(ev, 14),
        },
        _ => XEvent::Other,
    }
}


impl Window {
    /// Connect to the X11 server at `socket_path` and create a `width`x`height`
    /// window (with its GC) centred on the root window.
    pub fn connect(socket_path: &Path, width: u16, height: u16) -> Result<Window, String> {
        let stream = UnixStream::connect(socket_path)
            .map_err(|e| format!("cannot connect to {}: {e}", socket_path.display()))?;
        let mut conn = Conn::new(stream);

        // The display number (for Xauthority) is the socket's X<N> suffix.
        let display = socket_path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_prefix('X'))
            .and_then(|n| n.parse::<u32>().ok());
        let (auth_name, auth_data) = auth_for(display);
        let setup = conn.handshake(&auth_name, &auth_data)?;

        let mut big = false;
        let mut big_max = 0usize;
        if let Some((opcode, _, _)) = conn.query_extension("BIG-REQUESTS")? {
            match conn.enable_big_requests(opcode) {
                Ok(units) => {
                    big = true;
                    big_max = units as usize * 4;
                }
                Err(e) => eprintln!("BIG-REQUESTS not enabled: {e}"),
            }
        }
        let max_request_bytes = if big {
            big_max.min(BIG_MAX_REQUEST).saturating_sub(8)
        } else {
            (setup.max_request_length as usize * 4).min(DEFAULT_MAX_REQUEST)
        };

        let (depth, visual, bpp, scanline_pad) = {
            let screen = &setup.screens[0];
            choose_visual(screen, &setup.pixmap_formats)
        };
        let mut window = Window {
            conn,
            setup,
            window: 0,
            gc: 0,
            depth,
            bpp,
            scanline_pad,
            width,
            height,
            big,
            max_request_bytes,
            next_id: 0,
            pending_events: Vec::new(),
        };
        window.create_window(visual, depth)?;
        window.create_gc()?;
        window.map_window()?;
        Ok(window)
    }

    /// PutImage one rectangle. `pixels` are BGRA rows (`width * 4` stride,
    /// where `width` is the rectangle width), top-left origin.
    pub fn present(
        &mut self,
        pixels: &[u8],
        rect: (u16, u16, u16, u16),
    ) -> Result<(), String> {
        let (x, y, w, h) = rect;
        let x0 = x.min(self.width);
        let y0 = y.min(self.height);
        let x1 = ((x as u32 + w as u32).min(self.width as u32)) as u16;
        let y1 = ((y as u32 + h as u32).min(self.height as u32)) as u16;
        if x1 <= x0 || y1 <= y0 {
            return Ok(());
        }
        let rw = x1 - x0;
        let rh = y1 - y0;
        let stride = w as usize * 4;
        // Rows of the kept region start at the rect origin; only the visible
        // part is read, so a partially off-window rect still maps correctly.
        let needed = (rh as usize - 1) * stride + rw as usize * 4;
        if pixels.len() < needed {
            return Err(format!(
                "present: {} pixel bytes for {}x{} BGRA, need {needed}",
                pixels.len(),
                rw,
                rh
            ));
        }
        for (band_y, rows) in
            plan_bands(rw, rh, self.bpp, self.scanline_pad, self.max_request_bytes)
        {
            let dy = (y0 + band_y).min(i16::MAX as u16) as i16;
            let dx = x0.min(i16::MAX as u16) as i16;
            let req = if self.bpp == 32 {
                // The 32-bpp PutImage payload is the BGRA input itself (with
                // the ignored X/alpha byte zeroed), so skip the u32
                // intermediate and the per-pixel encoding loop.
                let offset = band_y as usize * stride;
                encode_put_image_bgra(
                    self.window,
                    self.gc,
                    self.depth,
                    self.bpp,
                    self.scanline_pad,
                    dx,
                    dy,
                    rw,
                    rows,
                    pixels.get(offset..).unwrap_or(&[]),
                    stride,
                    self.big,
                )
            } else {
                let mut px = Vec::with_capacity(rw as usize * rows as usize);
                for row in 0..rows as usize {
                    let start = (band_y as usize + row) * stride;
                    for col in 0..rw as usize {
                        let o = start + col * 4;
                        let b = pixels[o] as u32;
                        let g = pixels[o + 1] as u32;
                        let r = pixels[o + 2] as u32;
                        px.push((r << 16) | (g << 8) | b);
                    }
                }
                encode_put_image(
                    self.window,
                    self.gc,
                    self.depth,
                    self.bpp,
                    self.scanline_pad,
                    dx,
                    dy,
                    rw,
                    &px,
                    self.big,
                )
            };
            if req.is_empty() {
                return Err("cannot encode PutImage request".to_string());
            }
            self.conn.write_all(&req)?;
        }
        Ok(())
    }

    /// Round-trip to the server so every request written so far is processed.
    pub fn flush(&mut self) -> Result<(), String> {
        self.roundtrip()
    }

    /// Drain every queued X11 event without blocking. The socket is switched
    /// to non-blocking mode; a following [`Window::flush`] restores blocking
    /// mode for its round-trip.
    pub fn poll_events(&mut self) -> Vec<XEvent> {
        let mut events = std::mem::take(&mut self.pending_events);
        if let Err(e) = self.conn.stream.set_nonblocking(true) {
            eprintln!("X11 poll_events: cannot set non-blocking mode: {e}");
            return events;
        }
        loop {
            match self.conn.next_message(false) {
                Ok(Some(msg)) => {
                    if msg[0] & 0x7f == 1 {
                        continue; // stray reply
                    }
                    events.push(parse_x_event(&msg));
                }
                Ok(None) => break,
                Err(e) => {
                    eprintln!("X11 poll_events: {e}");
                    break;
                }
            }
        }
        events
    }

    fn alloc_id(&mut self) -> u32 {
        self.next_id = self.next_id.wrapping_add(1);
        self.setup.resource_id_base | (self.next_id & self.setup.resource_id_mask)
    }

    fn create_window(&mut self, visual: u32, depth: u8) -> Result<(), String> {
        let screen = &self.setup.screens[0];
        let root = screen.root;
        let black = screen.black_pixel;
        let x = (screen.width.saturating_sub(self.width) / 2) as i16;
        let y = (screen.height.saturating_sub(self.height) / 2) as i16;
        let window = self.alloc_id();

        let mut req = Vec::with_capacity(40);
        req.push(OP_CREATE_WINDOW);
        req.push(depth);
        req.extend_from_slice(&10u16.to_le_bytes());
        req.extend_from_slice(&window.to_le_bytes());
        req.extend_from_slice(&root.to_le_bytes());
        req.extend_from_slice(&x.to_le_bytes());
        req.extend_from_slice(&y.to_le_bytes());
        req.extend_from_slice(&self.width.to_le_bytes());
        req.extend_from_slice(&self.height.to_le_bytes());
        req.extend_from_slice(&0u16.to_le_bytes()); // border width
        req.extend_from_slice(&INPUT_OUTPUT.to_le_bytes());
        req.extend_from_slice(&visual.to_le_bytes());
        req.extend_from_slice(&(CW_BACK_PIXEL | CW_EVENT_MASK).to_le_bytes());
        req.extend_from_slice(&black.to_le_bytes());
        req.extend_from_slice(
            &(INPUT_EVENT_MASKS | EXPOSURE_MASK | STRUCTURE_NOTIFY_MASK).to_le_bytes(),
        );
        self.conn.write_all(&req)?;
        self.window = window;
        self.depth = depth;
        Ok(())
    }

    fn create_gc(&mut self) -> Result<(), String> {
        let gc = self.alloc_id();
        let mut req = Vec::with_capacity(24);
        req.push(OP_CREATE_GC);
        req.push(0);
        req.extend_from_slice(&6u16.to_le_bytes());
        req.extend_from_slice(&gc.to_le_bytes());
        req.extend_from_slice(&self.window.to_le_bytes());
        req.extend_from_slice(&(GC_FOREGROUND | GC_BACKGROUND).to_le_bytes());
        req.extend_from_slice(&0x00ff_ffffu32.to_le_bytes());
        req.extend_from_slice(&0u32.to_le_bytes());
        self.conn.write_all(&req)?;
        self.gc = gc;
        Ok(())
    }

    fn map_window(&mut self) -> Result<(), String> {
        let mut req = Vec::with_capacity(8);
        req.push(OP_MAP_WINDOW);
        req.push(0);
        req.extend_from_slice(&2u16.to_le_bytes());
        req.extend_from_slice(&self.window.to_le_bytes());
        self.conn.write_all(&req)
    }

    /// PutImage one rectangle of the pattern, split into request-sized bands.
    /// `frame` selects the animated pattern; `None` is the static one.
    fn draw_rect(
        &mut self,
        x: u16,
        y: u16,
        w: u16,
        h: u16,
        frame: Option<u64>,
    ) -> Result<(), String> {
        let x0 = x.min(self.width);
        let y0 = y.min(self.height);
        let x1 = ((x as u32 + w as u32).min(self.width as u32)) as u16;
        let y1 = ((y as u32 + h as u32).min(self.height as u32)) as u16;
        if x1 <= x0 || y1 <= y0 {
            return Ok(());
        }
        let rw = x1 - x0;
        let rh = y1 - y0;
        let mut pixels = Vec::with_capacity(rw as usize * rh as usize * 4);
        for row in 0..rh {
            let yy = y0 + row;
            for col in 0..rw {
                let xx = x0 + col;
                let p = match frame {
                    Some(f) => pattern_pixel(xx, yy, self.width, self.height, f),
                    None => static_pattern_pixel(xx, yy, self.width, self.height),
                };
                pixels.push((p & 0xff) as u8);
                pixels.push(((p >> 8) & 0xff) as u8);
                pixels.push(((p >> 16) & 0xff) as u8);
                pixels.push(0);
            }
        }
        self.present(&pixels, (x0, y0, rw, rh))
    }

    fn handle_event(&self, ev: &[u8], damage: &mut Damage, exposed: &mut bool) {
        if ev.len() < 32 {
            return;
        }
        match ev[0] & 0x7f {
            12 => {
                // Expose
                if le16(ev, 16) == 0 {
                    *exposed = true;
                    damage.add(le16(ev, 8), le16(ev, 10), le16(ev, 12), le16(ev, 14));
                }
            }
            0 => {
                eprintln!(
                    "X11 error {} (major {}, minor {}, resource 0x{:08x})",
                    ev[1],
                    ev[9],
                    ev[10],
                    le32(ev, 4)
                );
            }
            _ => {}
        }
    }

    fn drain_events(&mut self, damage: &mut Damage, exposed: &mut bool) -> Result<(), String> {
        while let Some(msg) = self.conn.next_message(false).map_err(|e| e.to_string())? {
            if msg[0] & 0x7f == 1 {
                continue; // stray reply
            }
            self.handle_event(&msg, damage, exposed);
        }
        // Coalesce early when many small expose rectangles pile up.
        if damage.len() > 4 {
            damage.merge();
        }
        Ok(())
    }

    /// Round-trip to make sure the server processed everything written so far.
    /// Input events that arrive meanwhile are stashed for `poll_events`
    /// instead of being dropped.
    fn roundtrip(&mut self) -> Result<(), String> {
        self.conn
            .stream
            .set_nonblocking(false)
            .map_err(|e| e.to_string())?;
        self.conn.write_all(&[OP_GET_INPUT_FOCUS, 0, 1, 0])?;
        loop {
            let msg = self
                .conn
                .next_message(true)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "X11 connection closed".to_string())?;
            match msg[0] & 0x7f {
                1 => return Ok(()),
                0 => {
                    return Err(format!(
                        "X11 error {} (major {}, minor {}, resource 0x{:08x})",
                        msg[1],
                        msg[9],
                        msg[10],
                        le32(&msg, 4)
                    ))
                }
                _ => self.pending_events.push(parse_x_event(&msg)),
            }
        }
    }

    fn run_cli(&mut self, opts: &Options) -> Result<i32, String> {
        self.conn
            .stream
            .set_nonblocking(true)
            .map_err(|e| e.to_string())?;
        let mut damage = Damage::new();
        let mut exposed = false;

        if opts.pattern {
            // Draw once the window is exposed (or after a short grace period).
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                self.drain_events(&mut damage, &mut exposed)?;
                if exposed || Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            if !exposed {
                // No Expose arrived before the grace period: draw anyway.
                damage.add(0, 0, self.width, self.height);
            }
            if !damage.is_empty() {
                for (x, y, w, h) in damage.take() {
                    self.draw_rect(x, y, w, h, None)?;
                }
            }
            self.flush()?;
            return Ok(0);
        }

        let frame_dur = Duration::from_secs_f64(1.0 / opts.fps as f64);
        let mut next = Instant::now();
        let mut frame = 0u64;
        let mut drawn = 0u64;
        let mut stats = Stats::new();

        loop {
            self.drain_events(&mut damage, &mut exposed)?;
            // The animated pattern redraws the whole window every frame.
            damage.add(0, 0, self.width, self.height);
            for (x, y, w, h) in damage.take() {
                self.draw_rect(x, y, w, h, Some(frame))?;
            }
            frame += 1;
            drawn += 1;
            stats.tick();
            if opts.frames != 0 && drawn >= opts.frames {
                break;
            }
            next += frame_dur;
            let now = Instant::now();
            if next > now {
                std::thread::sleep(next - now);
            } else {
                next = now;
            }
        }
        stats.report();
        self.flush()?;
        Ok(0)
    }
}

// ---------------------------------------------------------------------------
// stats
// ---------------------------------------------------------------------------

struct Stats {
    window_start: Instant,
    last_frame: Instant,
    frames: u64,
    samples: Vec<Duration>,
}

fn percentile(samples: &[Duration], p: u32) -> Duration {
    if samples.is_empty() {
        return Duration::ZERO;
    }
    let mut v = samples.to_vec();
    v.sort_unstable();
    let idx = ((v.len() as u64 - 1) * p as u64 / 100) as usize;
    v[idx]
}

impl Stats {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            window_start: now,
            last_frame: now,
            frames: 0,
            samples: Vec::new(),
        }
    }

    fn tick(&mut self) {
        let now = Instant::now();
        self.samples.push(now - self.last_frame);
        self.last_frame = now;
        self.frames += 1;
        if now - self.window_start >= Duration::from_secs(1) {
            self.report();
        }
    }

    /// Print the pending window (also used for short runs at exit).
    fn report(&mut self) {
        let elapsed = self.last_frame - self.window_start;
        if self.frames == 0 || elapsed.is_zero() {
            return;
        }
        let avg = self.samples.iter().sum::<Duration>() / self.samples.len().max(1) as u32;
        let p99 = percentile(&self.samples, 99);
        println!(
            "frames {}  fps {:.1}  avg {:.2} ms  p99 {:.2} ms",
            self.frames,
            self.frames as f64 / elapsed.as_secs_f64(),
            avg.as_secs_f64() * 1000.0,
            p99.as_secs_f64() * 1000.0
        );
        self.window_start = self.last_frame;
        self.frames = 0;
        self.samples.clear();
    }
}

// ---------------------------------------------------------------------------
// command line
// ---------------------------------------------------------------------------

struct Options {
    target: String,
    width: u16,
    height: u16,
    fps: u32,
    frames: u64,
    pattern: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            target: String::new(),
            width: 640,
            height: 480,
            fps: 30,
            frames: 0,
            pattern: false,
        }
    }
}

fn parse_size(s: &str) -> Result<(u16, u16), String> {
    let (w, h) = s
        .split_once(['x', 'X'])
        .ok_or_else(|| format!("invalid size: {s} (expected WxH)"))?;
    let w: u16 = w.parse().map_err(|_| format!("invalid width: {w}"))?;
    let h: u16 = h.parse().map_err(|_| format!("invalid height: {h}"))?;
    if w == 0 || h == 0 {
        return Err("size must be positive".to_string());
    }
    Ok((w, h))
}

fn parse_args(args: &[String]) -> Result<Options, String> {
    let mut opts = Options::default();
    let mut i = 0usize;
    let next_value = |i: &mut usize, what: &str| -> Result<String, String> {
        *i += 1;
        args.get(*i)
            .cloned()
            .ok_or_else(|| format!("{what} needs a value"))
    };
    while i < args.len() {
        let arg = &args[i];
        if let Some(v) = arg.strip_prefix("--size=") {
            let (w, h) = parse_size(v)?;
            opts.width = w;
            opts.height = h;
        } else if arg == "--size" {
            let v = next_value(&mut i, "--size")?;
            let (w, h) = parse_size(&v)?;
            opts.width = w;
            opts.height = h;
        } else if let Some(v) = arg.strip_prefix("--fps=") {
            opts.fps = v.parse().map_err(|_| format!("invalid fps: {v}"))?;
        } else if arg == "--fps" {
            let v = next_value(&mut i, "--fps")?;
            opts.fps = v.parse().map_err(|_| format!("invalid fps: {v}"))?;
        } else if let Some(v) = arg.strip_prefix("--frames=") {
            opts.frames = v.parse().map_err(|_| format!("invalid frame count: {v}"))?;
        } else if arg == "--frames" {
            let v = next_value(&mut i, "--frames")?;
            opts.frames = v.parse().map_err(|_| format!("invalid frame count: {v}"))?;
        } else if arg == "--pattern" {
            opts.pattern = true;
        } else if arg.starts_with('-') {
            return Err(format!("unknown presenter option: {arg}"));
        } else if opts.target.is_empty() {
            opts.target = arg.clone();
        } else {
            return Err(format!("unexpected argument: {arg}"));
        }
        i += 1;
    }
    if opts.target.is_empty() {
        return Err("presenter needs an X11 socket path or display".to_string());
    }
    if opts.fps == 0 {
        return Err("fps must be positive".to_string());
    }
    Ok(opts)
}

/// Hidden command entry point: `uml4t __presenter ...`.
pub fn main(args: &[String]) -> i32 {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print_usage();
        return 0;
    }
    match parse_args(args).and_then(run) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("Error: {e}");
            1
        }
    }
}

fn print_usage() {
    println!(
        "Usage: uml4t __presenter <x11-socket-path|:display> [options]\n\
         Present synthetic frames on the Termux:X11 server.\n\
         \n\
         Options:\n\
         \x20 --size WxH    window size (default 640x480)\n\
         \x20 --fps N       frames per second (default 30)\n\
         \x20 --frames N    stop after N frames (default: run until killed)\n\
         \x20 --pattern     draw the static test pattern once and exit"
    );
}

fn run(opts: Options) -> Result<i32, String> {
    let (socket, _display) = resolve_target(&opts.target)?;
    let mut window = Window::connect(&socket, opts.width, opts.height)?;
    window.run_cli(&opts)
}

// ---------------------------------------------------------------------------
// tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn build_setup_reply(
        vendor: &str,
        formats: &[(u8, u8, u8)],
        root_depth: u8,
        root_visual: u32,
        width: u16,
        height: u16,
    ) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&1u32.to_le_bytes()); // release
        body.extend_from_slice(&0x0200_0000u32.to_le_bytes()); // resource id base
        body.extend_from_slice(&0x001f_ffffu32.to_le_bytes()); // resource id mask
        body.extend_from_slice(&256u32.to_le_bytes()); // motion buffer
        body.extend_from_slice(&(vendor.len() as u16).to_le_bytes());
        body.extend_from_slice(&65535u16.to_le_bytes()); // max request length
        body.push(1); // screens
        body.push(formats.len() as u8);
        body.push(0); // image byte order: LSBFirst
        body.push(0); // bitmap bit order
        body.push(32); // bitmap scanline unit
        body.push(32); // bitmap scanline pad
        body.push(8); // min keycode
        body.push(255); // max keycode
        body.extend_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(vendor.as_bytes());
        body.resize(body.len() + pad4(vendor.len()), 0);
        for (depth, bpp, pad) in formats {
            body.extend_from_slice(&[*depth, *bpp, *pad, 0, 0, 0, 0, 0]);
        }
        // one screen
        body.extend_from_slice(&0x100u32.to_le_bytes()); // root
        body.extend_from_slice(&0x20u32.to_le_bytes()); // colormap
        body.extend_from_slice(&0xffff_ffffu32.to_le_bytes()); // white
        body.extend_from_slice(&0u32.to_le_bytes()); // black
        body.extend_from_slice(&0u32.to_le_bytes()); // input mask
        body.extend_from_slice(&width.to_le_bytes());
        body.extend_from_slice(&height.to_le_bytes());
        body.extend_from_slice(&300u16.to_le_bytes()); // mm width
        body.extend_from_slice(&200u16.to_le_bytes()); // mm height
        body.extend_from_slice(&1u16.to_le_bytes()); // min maps
        body.extend_from_slice(&1u16.to_le_bytes()); // max maps
        body.extend_from_slice(&root_visual.to_le_bytes());
        body.push(0); // backing store
        body.push(0); // save unders
        body.push(root_depth);
        body.push(1); // depths
        body.push(root_depth);
        body.push(0);
        body.extend_from_slice(&1u16.to_le_bytes()); // visuals
        body.extend_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(&root_visual.to_le_bytes());
        body.push(4); // TrueColor
        body.push(8); // bits per RGB
        body.extend_from_slice(&256u16.to_le_bytes()); // colormap entries
        body.extend_from_slice(&0x00ff_0000u32.to_le_bytes());
        body.extend_from_slice(&0x0000_ff00u32.to_le_bytes());
        body.extend_from_slice(&0x0000_00ffu32.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());

        let mut out = vec![1, 0];
        out.extend_from_slice(&X_PROTOCOL.to_le_bytes());
        out.extend_from_slice(&X_PROTOCOL_REVISION.to_le_bytes());
        out.extend_from_slice(&((body.len() / 4) as u16).to_le_bytes());
        out.extend_from_slice(&body);
        out
    }

    fn build_setup_failure(reason: &str) -> Vec<u8> {
        let mut out = vec![0, reason.len() as u8];
        out.extend_from_slice(&X_PROTOCOL.to_le_bytes());
        out.extend_from_slice(&X_PROTOCOL_REVISION.to_le_bytes());
        out.extend_from_slice(&(((reason.len() + 3) / 4) as u16).to_le_bytes());
        out.extend_from_slice(reason.as_bytes());
        out.resize(out.len() + pad4(reason.len()), 0);
        out
    }

    #[test]
    fn setup_reply_success() {
        let buf = build_setup_reply(
            "Test Vendor",
            &[(24, 32, 32), (32, 32, 32)],
            24,
            0x21,
            1280,
            720,
        );
        let s = parse_setup_reply(&buf).unwrap();
        assert_eq!(s.vendor, "Test Vendor");
        assert_eq!(s.max_request_length, 65535);
        assert_eq!(s.resource_id_base, 0x0200_0000);
        assert_eq!(s.image_byte_order, 0);
        assert_eq!(
            s.pixmap_formats,
            vec![
                PixmapFormat { depth: 24, bits_per_pixel: 32, scanline_pad: 32 },
                PixmapFormat { depth: 32, bits_per_pixel: 32, scanline_pad: 32 },
            ]
        );
        assert_eq!(s.screens.len(), 1);
        let sc = &s.screens[0];
        assert_eq!(sc.root, 0x100);
        assert_eq!(sc.width, 1280);
        assert_eq!(sc.height, 720);
        assert_eq!(sc.root_depth, 24);
        assert_eq!(sc.root_visual, 0x21);
        assert_eq!(sc.depths, vec![(24, vec![0x21])]);
    }

    #[test]
    fn setup_reply_failure() {
        let buf = build_setup_failure("Authorization required");
        let err = parse_setup_reply(&buf).unwrap_err();
        assert!(err.contains("Authorization required"), "{err}");
    }

    #[test]
    fn setup_reply_truncated() {
        let buf = build_setup_reply("v", &[(24, 32, 32)], 24, 1, 10, 10);
        assert!(parse_setup_reply(&buf[..20]).is_err());
        assert!(parse_setup_reply(&[]).is_err());
    }

    #[test]
    fn setup_request_layout() {
        let r = setup_request(b"MIT-MAGIC-COOKIE-1", &[1, 2, 3, 4]);
        assert_eq!(&r[..2], b"l\0");
        assert_eq!(le16(&r, 2), 11);
        assert_eq!(le16(&r, 4), 0);
        assert_eq!(le16(&r, 6), 18); // auth name length
        assert_eq!(le16(&r, 8), 4); // auth data length
        assert_eq!(le16(&r, 10), 0);
        assert_eq!(&r[12..30], b"MIT-MAGIC-COOKIE-1");
        assert_eq!(&r[32..36], &[1, 2, 3, 4]);
        assert_eq!(r.len(), 36);
        // empty auth is just the 12-byte header
        assert_eq!(setup_request(b"", b"").len(), 12);
    }

    #[test]
    fn put_image_encoding_and_padding() {
        // 32 bpp, 2x2 pixels: 24-byte header + 16 bytes = 40 bytes = 10 units.
        let px = [0x0012_3456u32, 0x0078_9abcu32, 0x00de_f012u32, 0x0034_5678u32];
        let req = encode_put_image(0x42, 0x43, 24, 32, 32, 5, 6, 2, &px, false);
        assert_eq!(req.len(), 40);
        assert_eq!(req[0], OP_PUT_IMAGE);
        assert_eq!(req[1], Z_PIXMAP);
        assert_eq!(le16(&req, 2), 10);
        assert_eq!(le32(&req, 4), 0x42);
        assert_eq!(le32(&req, 8), 0x43);
        assert_eq!(le16(&req, 12), 2); // width
        assert_eq!(le16(&req, 14), 2); // height
        assert_eq!(le16(&req, 16) as i16, 5); // dst x
        assert_eq!(le16(&req, 18) as i16, 6); // dst y
        assert_eq!(req[20], 0); // left pad
        assert_eq!(req[21], 24); // depth
        for (i, p) in px.iter().enumerate() {
            assert_eq!(le32(&req, 24 + i * 4), *p);
        }

        // 24 bpp, 3 pixels: 9 data bytes padded to 12; total 36 bytes = 9 units.
        let req = encode_put_image(
            1,
            2,
            24,
            24,
            32,
            0,
            0,
            3,
            &[0x0000_00ff, 0x0000_ff00, 0x00ff_0000],
            false,
        );
        assert_eq!(req.len(), 36);
        assert_eq!(le16(&req, 2), 9);
        assert_eq!(&req[24..27], &[0xff, 0x00, 0x00]); // blue: BGR order
        assert_eq!(&req[27..30], &[0x00, 0xff, 0x00]);
        assert_eq!(&req[30..33], &[0x00, 0x00, 0xff]);
        assert_eq!(&req[33..36], &[0, 0, 0]); // padding
    }

    #[test]
    fn put_image_big_request_encoding() {
        // One row of 65530 pixels at 32 bpp: 24 + 262120 = 262144 bytes =
        // 65536 units, one unit over what the 16-bit length field can hold.
        let px = vec![0u32; 65530];
        let req = encode_put_image(7, 8, 24, 32, 32, 0, 0, 65530, &px, true);
        assert_eq!(req.len(), 262148);
        assert_eq!(le16(&req, 2), 0); // length sentinel
        assert_eq!(le32(&req, 4), 65537); // units including the length word
        assert_eq!(le32(&req, 8), 7); // drawable follows the big length

        // Without BIG-REQUESTS the request cannot be encoded.
        assert!(encode_put_image(7, 8, 24, 32, 32, 0, 0, 65530, &px, false).is_empty());

        // A big-capable server still gets the compact form when it fits.
        let req = encode_put_image(7, 8, 24, 32, 32, 0, 0, 10, &[0u32; 10], true);
        assert_eq!(le16(&req, 2), 16);
        assert_eq!(le32(&req, 4), 7);
    }

    #[test]
    fn bands_split_at_256k() {
        // 640 px at 32 bpp = 2560 bytes per row; 102 rows + 24 = 261144 bytes.
        assert_eq!(
            plan_bands(640, 300, 32, 32, DEFAULT_MAX_REQUEST),
            vec![(0, 102), (102, 102), (204, 96)]
        );
        // Exact boundary: 65530 px * 4 + 24 = 262144 = 256 KiB, one row each.
        assert_eq!(
            plan_bands(65530, 2, 32, 32, DEFAULT_MAX_REQUEST),
            vec![(0, 1), (1, 1)]
        );
        // With BIG-REQUESTS the whole frame fits in one request.
        assert_eq!(
            plan_bands(640, 1000, 32, 32, BIG_MAX_REQUEST),
            vec![(0, 1000)]
        );
        // A tiny budget still makes progress one row at a time.
        assert_eq!(plan_bands(640, 3, 32, 32, 100), vec![(0, 1), (1, 1), (2, 1)]);
        assert!(plan_bands(640, 0, 32, 32, DEFAULT_MAX_REQUEST).is_empty());
        assert!(plan_bands(0, 10, 32, 32, DEFAULT_MAX_REQUEST).is_empty());
    }

    /// Deterministic pseudo-random BGRA bytes, including non-zero alpha, so
    /// the fast path really has to reproduce the generic path's zeroed
    /// X/alpha byte.
    fn bgra_frame(width: u16, height: u16, seed: u32) -> Vec<u8> {
        let mut out = Vec::with_capacity(width as usize * height as usize * 4);
        let mut s = seed | 1;
        for _ in 0..width as usize * height as usize * 4 {
            s = s.wrapping_mul(1664525).wrapping_add(1013904223);
            out.push((s >> 24) as u8);
        }
        out
    }

    /// The pre-optimization 32-bpp path: BGRA -> 0x00RRGGBB pixels, then the
    /// generic PutImage encoder.
    fn encode_generic_bgra(
        drawable: u32,
        gc: u32,
        depth: u8,
        scanline_pad: u8,
        dst_x: i16,
        dst_y: i16,
        width: u16,
        height: u16,
        bgra: &[u8],
        stride: usize,
        big: bool,
    ) -> Vec<u8> {
        let mut px = Vec::with_capacity(width as usize * height as usize);
        for row in 0..height as usize {
            for col in 0..width as usize {
                let o = row * stride + col * 4;
                let b = bgra[o] as u32;
                let g = bgra[o + 1] as u32;
                let r = bgra[o + 2] as u32;
                px.push((r << 16) | (g << 8) | b);
            }
        }
        encode_put_image(drawable, gc, depth, 32, scanline_pad, dst_x, dst_y, width, &px, big)
    }

    #[test]
    fn bgra_fast_path_matches_generic_path() {
        for (w, h) in [(640u16, 480u16), (1280, 720), (1280, 1024), (641, 481)] {
            let stride = w as usize * 4;
            let frame = bgra_frame(w, h, u32::from(w) * 7 + u32::from(h));
            // Every band the presenter would send, without BIG-REQUESTS.
            let bands = plan_bands(w, h, 32, 32, DEFAULT_MAX_REQUEST);
            assert!(!bands.is_empty());
            for (band_y, rows) in bands {
                let src = &frame[band_y as usize * stride..];
                let fast = encode_put_image_bgra(
                    0x11, 0x22, 24, 32, 32, 3, 4, w, rows, src, stride, false,
                );
                let generic =
                    encode_generic_bgra(0x11, 0x22, 24, 32, 3, 4, w, rows, src, stride, false);
                assert_eq!(fast, generic, "{w}x{h} band {band_y}+{rows}");
                assert!(!fast.is_empty());
            }
            // The whole frame with BIG-REQUESTS.
            let fast = encode_put_image_bgra(
                0x11, 0x22, 24, 32, 32, 3, 4, w, h, &frame, stride, true,
            );
            let generic =
                encode_generic_bgra(0x11, 0x22, 24, 32, 3, 4, w, h, &frame, stride, true);
            assert_eq!(fast, generic, "{w}x{h} whole frame");
            assert!(!fast.is_empty());
        }

        // Odd width with a 64-bit scanline pad exercises row padding.
        let (w, h) = (641u16, 3u16);
        let frame = bgra_frame(w, h, 99);
        let stride = w as usize * 4;
        let fast = encode_put_image_bgra(1, 2, 24, 32, 64, 0, 0, w, h, &frame, stride, false);
        let generic = encode_generic_bgra(1, 2, 24, 64, 0, 0, w, h, &frame, stride, false);
        assert_eq!(fast, generic);
    }

    #[test]
    fn bgra_fast_path_partial_rectangle() {
        // A rect that starts inside a larger frame: rows come from the frame
        // stride, not from the rectangle width.
        let (fw, fh) = (800u16, 600u16);
        let frame = bgra_frame(fw, fh, 1234);
        let stride = fw as usize * 4;
        let (x, y, w, h) = (37u16, 21u16, 300u16, 200u16);
        let src = &frame[y as usize * stride..];
        let fast =
            encode_put_image_bgra(9, 8, 24, 32, 32, x as i16, y as i16, w, h, src, stride, false);
        let generic =
            encode_generic_bgra(9, 8, 24, 32, x as i16, y as i16, w, h, src, stride, false);
        assert_eq!(fast, generic);
        assert!(!fast.is_empty());
    }

    #[test]
    fn bgra_fast_path_rejects_short_input_before_allocating() {
        // 65535x65535 would size the request at ~16 GiB; with only 4 bytes of
        // input the slice is rejected up front instead of attempting the
        // allocation (which aborts on constrained targets).
        let out = encode_put_image_bgra(
            0x11,
            0x22,
            24,
            32,
            32,
            0,
            0,
            65535,
            65535,
            &[0u8; 4],
            65535 * 4,
            true,
        );
        assert!(out.is_empty());
    }

    /// Debug-profile indicative timing of the 32-bpp PutImage encoding for a
    /// 1280x1024 frame: generic path (BGRA -> u32 -> bytes) versus the direct
    /// BGRA row encoder. Run with
    /// `cargo test -- --ignored --nocapture presenter_32bpp_timing`.
    #[test]
    #[ignore]
    fn presenter_32bpp_timing() {
        let (w, h) = (1280u16, 1024u16);
        let stride = w as usize * 4;
        let frame = bgra_frame(w, h, 42);
        let reps = 5u32;

        let t = Instant::now();
        for _ in 0..reps {
            let req =
                encode_generic_bgra(0x11, 0x22, 24, 32, 0, 0, w, h, &frame, stride, true);
            assert_eq!(req.len(), PUT_IMAGE_HEADER + w as usize * h as usize * 4 + 4);
        }
        let old = t.elapsed() / reps;

        let t = Instant::now();
        for _ in 0..reps {
            let req =
                encode_put_image_bgra(0x11, 0x22, 24, 32, 32, 0, 0, w, h, &frame, stride, true);
            assert_eq!(req.len(), PUT_IMAGE_HEADER + w as usize * h as usize * 4 + 4);
        }
        let new = t.elapsed() / reps;

        println!("1280x1024 32-bpp PutImage encode (debug profile, indicative):");
        println!("  generic path (BGRA -> u32 -> bytes): {old:?}");
        println!("  fast path (BGRA rows direct):       {new:?}");
        println!(
            "  speedup: {:.2}x",
            old.as_secs_f64() / new.as_secs_f64().max(f64::MIN_POSITIVE)
        );
    }

    #[test]
    fn damage_add_merge_take() {
        let mut d = Damage::new();
        assert!(d.is_empty());
        d.add(0, 0, 10, 10);
        d.add(20, 20, 5, 5);
        d.merge();
        assert_eq!(d.len(), 2);
        // Overlapping rectangles coalesce into their bounding box.
        d.add(5, 5, 10, 10);
        d.merge();
        assert_eq!(d.len(), 2);
        assert_eq!(d.take(), vec![(0, 0, 15, 15), (20, 20, 5, 5)]);
        assert!(d.take().is_empty());

        // Empty rectangles are ignored and adjacency merges too.
        d.add(0, 0, 0, 5);
        assert!(d.is_empty());
        d.add(0, 0, 10, 10);
        d.add(10, 0, 5, 5);
        assert_eq!(d.take(), vec![(0, 0, 15, 10)]);

        // Non-touching rectangles stay separate.
        d.add(0, 0, 4, 4);
        d.add(100, 100, 4, 4);
        assert_eq!(d.take(), vec![(0, 0, 4, 4), (100, 100, 4, 4)]);
    }

    #[test]
    fn pattern_is_deterministic() {
        for y in [0u16, 10, 100, 479] {
            for x in [0u16, 1, 320, 639] {
                assert_eq!(
                    pattern_pixel(x, y, 640, 480, 7),
                    pattern_pixel(x, y, 640, 480, 7)
                );
                assert_eq!(
                    static_pattern_pixel(x, y, 640, 480),
                    static_pattern_pixel(x, y, 640, 480)
                );
            }
        }
        // The moving square makes frames differ.
        assert!((0..640).any(|x| (0..480)
            .any(|y| pattern_pixel(x, y, 640, 480, 0) != pattern_pixel(x, y, 640, 480, 10))));
        // Color bars: two x positions inside the first bar agree.
        assert_eq!(pattern_pixel(10, 100, 640, 480, 40), pattern_pixel(70, 100, 640, 480, 40));
        // The static pattern has a white border.
        assert_eq!(static_pattern_pixel(0, 0, 640, 480), 0x00ff_ffff);
    }

    #[test]
    fn xauthority_cookie_lookup() {
        let cookie = [0xaau8; 16];
        let mut data = Vec::new();
        data.extend_from_slice(&256u16.to_be_bytes()); // FamilyLocal
        data.extend_from_slice(&4u16.to_be_bytes());
        data.extend_from_slice(b"host");
        data.extend_from_slice(&1u16.to_be_bytes());
        data.extend_from_slice(b"0");
        data.extend_from_slice(&18u16.to_be_bytes());
        data.extend_from_slice(b"MIT-MAGIC-COOKIE-1");
        data.extend_from_slice(&16u16.to_be_bytes());
        data.extend_from_slice(&cookie);
        assert_eq!(
            parse_xauthority(&data, "0"),
            Some((b"MIT-MAGIC-COOKIE-1".to_vec(), cookie.to_vec()))
        );
        // A different display falls back to the only cookie.
        assert_eq!(
            parse_xauthority(&data, "1"),
            Some((b"MIT-MAGIC-COOKIE-1".to_vec(), cookie.to_vec()))
        );
        assert_eq!(parse_xauthority(&[], "0"), None);
    }

    #[test]
    fn write_retries_when_send_buffer_is_full() {
        use std::os::unix::io::AsRawFd;

        extern "C" {
            fn setsockopt(
                fd: std::ffi::c_int,
                level: std::ffi::c_int,
                optname: std::ffi::c_int,
                optval: *const u8,
                optlen: u32,
            ) -> std::ffi::c_int;
        }
        const SOL_SOCKET: std::ffi::c_int = 1;
        const SO_SNDBUF: std::ffi::c_int = 7;

        let (writer, mut reader) = UnixStream::pair().unwrap();
        let sndbuf: std::ffi::c_int = 4096;
        let rc = unsafe {
            setsockopt(
                writer.as_raw_fd(),
                SOL_SOCKET,
                SO_SNDBUF,
                &sndbuf as *const std::ffi::c_int as *const u8,
                std::mem::size_of::<std::ffi::c_int>() as u32,
            )
        };
        assert_eq!(rc, 0);

        // One 256x192 PutImage: ~192 KiB, far beyond the 4 KiB send buffer.
        let req = encode_put_image(
            1,
            2,
            24,
            32,
            32,
            0,
            0,
            256,
            &vec![0x1234_5678u32; 256 * 192],
            false,
        );
        assert!(req.len() > 128 * 1024);
        let expected = req.clone();

        // The reader drains slowly, forcing the writer into WouldBlock.
        let drain = std::thread::spawn(move || {
            let mut got = Vec::new();
            let mut buf = [0u8; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        got.extend_from_slice(&buf[..n]);
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Err(_) => break,
                }
            }
            got
        });

        // The presenter's socket is non-blocking while it presents.
        writer.set_nonblocking(true).unwrap();
        let mut conn = Conn::new(writer);
        conn.write_all(&req).unwrap();
        drop(conn); // close so the reader sees EOF

        let got = drain.join().unwrap();
        assert_eq!(got.len(), expected.len());
        assert_eq!(got, expected);
    }

    // -- mock X server (no X11 involved: just the wire protocol) -------------

    fn send_reply(s: &mut UnixStream, seq: u16, field: u32) {
        let mut msg = vec![1u8, 0];
        msg.extend_from_slice(&seq.to_le_bytes());
        msg.extend_from_slice(&0u32.to_le_bytes()); // additional data length
        msg.extend_from_slice(&field.to_le_bytes());
        msg.extend_from_slice(&[0u8; 20]);
        s.write_all(&msg).unwrap();
    }

    fn send_event(s: &mut UnixStream, mut ev: [u8; 32]) {
        ev[2..4].copy_from_slice(&0u16.to_le_bytes());
        s.write_all(&ev).unwrap();
    }

    /// Serve one client: X11 setup, then the requests the presenter makes.
    /// Returns `(opcode, request bytes)` for every request after setup.
    fn mock_x_server(
        listener: std::os::unix::net::UnixListener,
        setup: Vec<u8>,
    ) -> std::thread::JoinHandle<Vec<(u8, usize)>> {
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();

            // setup request: 12-byte header, then padded auth name + data
            let mut hdr = [0u8; 12];
            s.read_exact(&mut hdr).unwrap();
            assert_eq!(hdr[0], b'l');
            let name_len = u16::from_le_bytes([hdr[6], hdr[7]]) as usize;
            let data_len = u16::from_le_bytes([hdr[8], hdr[9]]) as usize;
            let mut rest = vec![0u8; (name_len + 3) / 4 * 4 + (data_len + 3) / 4 * 4];
            s.read_exact(&mut rest).unwrap();
            s.write_all(&setup).unwrap();

            let mut seen = Vec::new();
            let mut seq = 1u16;
            loop {
                let mut hdr = [0u8; 4];
                if s.read_exact(&mut hdr).is_err() {
                    break;
                }
                let opcode = hdr[0];
                let mut units = u16::from_le_bytes([hdr[2], hdr[3]]) as usize;
                if units == 0 {
                    // BIG-REQUESTS form: 32-bit length including its own word.
                    let mut big = [0u8; 4];
                    s.read_exact(&mut big).unwrap();
                    units = u32::from_le_bytes(big) as usize;
                    let mut body = vec![0u8; units * 4 - 4];
                    s.read_exact(&mut body).unwrap();
                    seen.push((opcode, units * 4));
                    continue;
                }
                let mut body = vec![0u8; units * 4 - 4];
                s.read_exact(&mut body).unwrap();
                seen.push((opcode, units * 4));
                match opcode {
                    OP_QUERY_EXTENSION => {
                        send_reply(&mut s, seq, 0); // extension not present
                        seq += 1;
                    }
                    OP_MAP_WINDOW => {
                        let mut ev = [0u8; 32];
                        ev[0] = 19; // MapNotify
                        send_event(&mut s, ev);
                        let mut ev = [0u8; 32];
                        ev[0] = 12; // Expose
                        ev[12..14].copy_from_slice(&32u16.to_le_bytes());
                        ev[14..16].copy_from_slice(&16u16.to_le_bytes());
                        send_event(&mut s, ev);
                    }
                    OP_GET_INPUT_FOCUS => {
                        send_reply(&mut s, seq, 0);
                        break;
                    }
                    _ => {}
                }
            }
            seen
        })
    }

    #[test]
    fn presents_against_mock_x_server() {
        let dir = std::env::temp_dir().join(format!("uml4t-presenter-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("X0");
        let setup = build_setup_reply("MockX", &[(24, 32, 32)], 24, 0x21, 320, 240);
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let server = mock_x_server(listener, setup);

        let opts = Options {
            target: sock.to_string_lossy().into_owned(),
            width: 32,
            height: 16,
            fps: 1000,
            frames: 2,
            pattern: false,
        };
        assert_eq!(run(opts).unwrap(), 0);

        let seen = server.join().unwrap();
        let ops: Vec<u8> = seen.iter().map(|(o, _)| *o).collect();
        for want in [
            OP_CREATE_WINDOW,
            OP_CREATE_GC,
            OP_MAP_WINDOW,
            OP_PUT_IMAGE,
            OP_GET_INPUT_FOCUS,
        ] {
            assert!(ops.contains(&want), "missing opcode {want}: {ops:?}");
        }
        // Two full frames of 32x16 at 32 bpp: 24 + 2048 bytes each.
        let puts: Vec<usize> = seen
            .iter()
            .filter(|(o, _)| *o == OP_PUT_IMAGE)
            .map(|(_, n)| *n)
            .collect();
        assert_eq!(puts, vec![2072, 2072]);
        std::fs::remove_dir_all(&dir).ok();
    }

    // -- X11 event parsing -------------------------------------------------

    fn event(code: u8) -> [u8; 32] {
        let mut ev = [0u8; 32];
        ev[0] = code;
        ev
    }

    fn put16(ev: &mut [u8; 32], off: usize, value: u16) {
        ev[off..off + 2].copy_from_slice(&value.to_le_bytes());
    }

    #[test]
    fn parses_key_press_and_release() {
        let mut ev = event(2);
        ev[1] = 38; // X keycode for 'a'
        assert_eq!(
            parse_x_event(&ev),
            XEvent::Key { pressed: true, keycode: 38 }
        );
        ev[0] = 3;
        assert_eq!(
            parse_x_event(&ev),
            XEvent::Key { pressed: false, keycode: 38 }
        );
        // High bit of the event code is the send_event flag.
        ev[0] = 3 | 0x80;
        assert_eq!(
            parse_x_event(&ev),
            XEvent::Key { pressed: false, keycode: 38 }
        );
    }

    #[test]
    fn parses_button_press_and_release() {
        let mut ev = event(4);
        ev[1] = 1;
        put16(&mut ev, 24, 100);
        put16(&mut ev, 26, 200);
        assert_eq!(
            parse_x_event(&ev),
            XEvent::Button { pressed: true, button: 1, x: 100, y: 200 }
        );
        ev[0] = 5;
        ev[1] = 5; // wheel down
        assert_eq!(
            parse_x_event(&ev),
            XEvent::Button { pressed: false, button: 5, x: 100, y: 200 }
        );
    }

    #[test]
    fn parses_motion() {
        let mut ev = event(6);
        put16(&mut ev, 24, 640);
        put16(&mut ev, 26, 480);
        assert_eq!(parse_x_event(&ev), XEvent::Motion { x: 640, y: 480 });
        // Negative coordinates are signed.
        put16(&mut ev, 24, (-5i16) as u16);
        assert_eq!(parse_x_event(&ev), XEvent::Motion { x: -5, y: 480 });
    }

    #[test]
    fn parses_expose_and_configure() {
        let mut ev = event(12);
        put16(&mut ev, 8, 10);
        put16(&mut ev, 10, 20);
        put16(&mut ev, 12, 300);
        put16(&mut ev, 14, 200);
        assert_eq!(
            parse_x_event(&ev),
            XEvent::Expose { x: 10, y: 20, w: 300, h: 200 }
        );

        let mut ev = event(22);
        put16(&mut ev, 12, 800);
        put16(&mut ev, 14, 600);
        assert_eq!(parse_x_event(&ev), XEvent::Configure { w: 800, h: 600 });
    }

    #[test]
    fn parses_other_and_short_events() {
        assert_eq!(parse_x_event(&event(0)), XEvent::Other); // error
        assert_eq!(parse_x_event(&event(1)), XEvent::Other); // reply
        assert_eq!(parse_x_event(&[2, 38]), XEvent::Other); // truncated
    }
}
