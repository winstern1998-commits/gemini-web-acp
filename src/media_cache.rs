use crate::acp::decode_base64;
use crate::lock::atomic_replace_file;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use uuid::Uuid;

// Assumption: ORCA-A04 (see docs/ORCA_ASSUMPTIONS.md)
/// Mobile-safe target ceiling for static raster images (~2.38 MiB), safely below
/// Orca Mobile's ~2.997 MiB (`3,142,570` B) `files.readChatImage` raw binary cap.
pub const MOBILE_SAFE_STATIC_IMAGE_BYTES: usize = 2_500_000;
/// Mobile-safe file ceiling for animated GIF/WebP images (~2.67 MiB) delivered via `file:///`.
pub const MOBILE_SAFE_ANIMATED_FILE_BYTES: usize = 2_800_000;
/// Orca Desktop static raster image preview cap (8 MiB = 8,388,608 bytes).
pub const MAX_STATIC_IMAGE_BYTES: usize = 8 * 1024 * 1024;
/// Orca ACP `tool_call` attachment cap (10 MiB = 10,485,760 bytes), enabling Mobile chunked reads.
pub const MAX_ANIMATED_ATTACHMENT_BYTES: usize = 10 * 1024 * 1024;
/// Backwards-compatible alias for the 8 MiB `MediaCache::store_image` preview cap.
pub const MAX_IMAGE_BYTES: usize = MAX_STATIC_IMAGE_BYTES;
pub const MEDIA_DIR_NAME: &str = "media";
pub const DEFAULT_CACHE_MAX_AGE_DAYS: u64 = 30;
pub const DEFAULT_CACHE_MAX_TOTAL_BYTES: u64 = 200 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedImage {
    pub path: PathBuf,
    pub file_uri: String,
    pub sha256: String,
    pub ext: &'static str,
    pub size_bytes: usize,
}

#[derive(Debug, Clone)]
pub struct MediaCache {
    media_dir: PathBuf,
    max_age: Duration,
    max_total_bytes: u64,
}

impl MediaCache {
    pub fn new(data_dir: impl AsRef<Path>) -> Self {
        Self::with_limits(
            data_dir,
            Duration::from_secs(DEFAULT_CACHE_MAX_AGE_DAYS * 24 * 60 * 60),
            DEFAULT_CACHE_MAX_TOTAL_BYTES,
        )
    }

    pub fn with_limits(
        data_dir: impl AsRef<Path>,
        max_age: Duration,
        max_total_bytes: u64,
    ) -> Self {
        Self {
            media_dir: data_dir.as_ref().join(MEDIA_DIR_NAME),
            max_age,
            max_total_bytes,
        }
    }

    pub fn media_dir(&self) -> &Path {
        &self.media_dir
    }

    /// Validate image bytes (size <= 8 MiB, valid raster image magic bytes), persist
    /// atomically under `<data_dir>/media/<sha256>.<ext>` (reusing existing deduplicated files),
    /// opportunistically prune old/oversized cache entries, and return its `file:///` URI.
    pub fn store_image(
        &self,
        bytes: &[u8],
        content_type: Option<&str>,
    ) -> Result<CachedImage, String> {
        if bytes.is_empty() {
            return Err("Refusing to cache empty image payload".to_string());
        }
        if bytes.len() > MAX_IMAGE_BYTES {
            return Err(format!(
                "Image size {} bytes exceeds Orca 8 MiB ({} bytes) preview cap",
                bytes.len(),
                MAX_IMAGE_BYTES
            ));
        }
        let ext = detect_image_extension(bytes, content_type).ok_or_else(|| {
            format!(
                "Unsupported or non-image payload (content-type={:?}, len={})",
                content_type,
                bytes.len()
            )
        })?;

        fs::create_dir_all(&self.media_dir).map_err(|e| {
            format!(
                "Failed to create media cache directory '{}': {}",
                self.media_dir.display(),
                e
            )
        })?;

        let sha256 = sha256_hex(bytes);
        let dest = self.media_dir.join(format!("{}.{}", sha256, ext));

        let already_valid = fs::metadata(&dest)
            .map(|m| m.is_file() && m.len() == bytes.len() as u64)
            .unwrap_or(false);

        if already_valid {
            // Best-effort mtime refresh so recently reused images stay fresh under LRU pruning
            let _ = touch_file_mtime(&dest, SystemTime::now());
        } else {
            let tmp = self
                .media_dir
                .join(format!(".{}.{}.tmp", sha256, Uuid::new_v4()));
            fs::write(&tmp, bytes).map_err(|e| {
                format!(
                    "Failed to write temp media file '{}': {}",
                    tmp.display(),
                    e
                )
            })?;
            atomic_replace_file(&tmp, &dest)?;
        }

        // Fail-open housekeeping: never fail the caller if pruning encounters an OS error
        let _ = self.prune_keeping(Some(&dest));

        let file_uri = path_to_file_uri(&dest);
        Ok(CachedImage {
            path: dest,
            file_uri,
            sha256,
            ext,
            size_bytes: bytes.len(),
        })
    }

    /// Prune cached image files older than `max_age` or exceeding `max_total_bytes` (oldest first).
    /// Returns the number of deleted files. Always preserves `keep_path` if provided.
    pub fn prune_keeping(&self, keep_path: Option<&Path>) -> Result<usize, String> {
        let entries = match fs::read_dir(&self.media_dir) {
            Ok(rd) => rd,
            Err(_) => return Ok(0),
        };

        let now = SystemTime::now();
        let mut files: Vec<(PathBuf, u64, SystemTime)> = Vec::new();

        for entry in entries.flatten() {
            let path = entry.path();
            let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            // Skip in-flight temp files
            if file_name.starts_with('.') || file_name.ends_with(".tmp") {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let mtime = meta.modified().unwrap_or(now);
            files.push((path, meta.len(), mtime));
        }

        let mut removed = 0usize;
        let mut retained: Vec<(PathBuf, u64, SystemTime)> = Vec::with_capacity(files.len());

        // Pass 1: Remove files older than max_age (when max_age > 0)
        for (path, size, mtime) in files {
            let is_kept = keep_path.map(|k| k == path.as_path()).unwrap_or(false);
            let expired = !is_kept
                && !self.max_age.is_zero()
                && now
                    .duration_since(mtime)
                    .map(|age| age > self.max_age)
                    .unwrap_or(false);
            if expired {
                if fs::remove_file(&path).is_ok() {
                    removed += 1;
                }
            } else {
                retained.push((path, size, mtime));
            }
        }

        // Pass 2: Enforce max_total_bytes by evicting oldest files first
        if self.max_total_bytes > 0 {
            let mut total_bytes: u64 = retained.iter().map(|(_, sz, _)| *sz).sum();
            if total_bytes > self.max_total_bytes {
                retained.sort_by_key(|(_, _, mtime)| *mtime);
                for (path, size, _) in retained {
                    if total_bytes <= self.max_total_bytes {
                        break;
                    }
                    if keep_path.map(|k| k == path.as_path()).unwrap_or(false) {
                        continue;
                    }
                    if fs::remove_file(&path).is_ok() {
                        total_bytes = total_bytes.saturating_sub(size);
                        removed += 1;
                    }
                }
            }
        }

        Ok(removed)
    }
}

fn touch_file_mtime(path: &Path, time: SystemTime) -> std::io::Result<()> {
    let file = OpenOptions::new().write(true).open(path)?;
    file.set_modified(time)
}

/// Detect supported raster image extension strictly from magic bytes, rejecting
/// explicit non-image content types (e.g. HTML 403/login pages).
pub fn detect_image_extension(bytes: &[u8], content_type: Option<&str>) -> Option<&'static str> {
    if let Some(ct) = content_type {
        let mime = ct
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !mime.is_empty()
            && (mime.starts_with("text/")
                || mime == "application/json"
                || mime == "application/xml"
                || mime == "application/xhtml+xml"
                || mime == "image/svg+xml")
        {
            return None;
        }
    }

    // PNG: 89 50 4E 47 0D 0A 1A 0A
    if bytes.len() >= 8 && bytes[..8] == [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A] {
        return Some("png");
    }
    // JPEG: FF D8 FF
    if bytes.len() >= 3 && bytes[..3] == [0xFF, 0xD8, 0xFF] {
        return Some("jpg");
    }
    // GIF: GIF87a / GIF89a
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        return Some("gif");
    }
    // WebP: RIFF....WEBP
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("webp");
    }

    None
}

/// Canonical MIME type for a detected raster image extension.
pub fn mime_for_image_extension(ext: &str) -> &'static str {
    match ext {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        _ => "application/octet-stream",
    }
}

/// Inspect a RIFF/WEBP container to determine whether it is an animated WebP.
/// Returns `true` if a `VP8X` extended header sets the Animation flag (`0x02`)
/// and/or an `ANIM` chunk is present. Returns `false` for static VP8/VP8L/VP8X
/// WebP images and non-WebP payloads.
pub fn is_animated_webp(bytes: &[u8]) -> bool {
    if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return false;
    }

    let mut offset = 12usize;
    while offset + 8 <= bytes.len() {
        let fourcc = &bytes[offset..offset + 4];
        let chunk_size = u32::from_le_bytes([
            bytes[offset + 4],
            bytes[offset + 5],
            bytes[offset + 6],
            bytes[offset + 7],
        ]) as usize;
        let payload_start = offset + 8;

        if fourcc == b"VP8X" {
            if chunk_size >= 1 && payload_start < bytes.len() && (bytes[payload_start] & 0x02) != 0
            {
                return true;
            }
        } else if fourcc == b"ANIM" {
            return true;
        }

        let padded_size = match chunk_size.checked_add(chunk_size & 1) {
            Some(v) => v,
            None => break,
        };
        let next_offset = match payload_start.checked_add(padded_size) {
            Some(v) => v,
            None => break,
        };
        if next_offset > bytes.len() {
            break;
        }
        offset = next_offset;
    }

    false
}

/// Inspect a GIF87a/GIF89a byte stream to determine whether it contains more
/// than one image frame (animated GIF). Single-frame GIFs (with or without
/// extension blocks) return `false`.
pub fn is_animated_gif(bytes: &[u8]) -> bool {
    if bytes.len() < 13 || (&bytes[..6] != b"GIF87a" && &bytes[..6] != b"GIF89a") {
        return false;
    }

    let lsd_packed = bytes[10];
    let mut pos = 13usize;
    if (lsd_packed & 0x80) != 0 {
        let gct_size = 3usize << ((lsd_packed & 0x07) + 1);
        pos = match pos.checked_add(gct_size) {
            Some(p) if p <= bytes.len() => p,
            _ => return false,
        };
    }

    let mut frame_count = 0usize;
    while pos < bytes.len() {
        match bytes[pos] {
            // GIF Trailer
            0x3B => break,
            // Image Descriptor (1 frame)
            0x2C => {
                if pos + 10 > bytes.len() {
                    break;
                }
                frame_count += 1;
                if frame_count > 1 {
                    return true;
                }
                let img_packed = bytes[pos + 9];
                pos += 10;
                if (img_packed & 0x80) != 0 {
                    let lct_size = 3usize << ((img_packed & 0x07) + 1);
                    pos = match pos.checked_add(lct_size) {
                        Some(p) if p <= bytes.len() => p,
                        _ => break,
                    };
                }
                // LZW Minimum Code Size byte
                if pos >= bytes.len() {
                    break;
                }
                pos += 1;
                if !skip_gif_sub_blocks(bytes, &mut pos) {
                    break;
                }
            }
            // Extension Introducer (Graphic Control, Application e.g. NETSCAPE2.0, Comment, Plain Text)
            0x21 => {
                if pos + 2 > bytes.len() {
                    break;
                }
                pos += 2;
                if !skip_gif_sub_blocks(bytes, &mut pos) {
                    break;
                }
            }
            // Tolerate stray zero padding bytes between blocks
            0x00 => {
                pos += 1;
            }
            _ => break,
        }
    }

    frame_count > 1
}

fn skip_gif_sub_blocks(bytes: &[u8], pos: &mut usize) -> bool {
    while *pos < bytes.len() {
        let block_len = bytes[*pos] as usize;
        *pos += 1;
        if block_len == 0 {
            return true;
        }
        match pos.checked_add(block_len) {
            Some(next) if next <= bytes.len() => {
                *pos = next;
            }
            _ => {
                *pos = bytes.len();
                return false;
            }
        }
    }
    false
}

/// Returns `true` for animated WebP or multi-frame animated GIF; returns `false`
/// for PNG, JPEG, static WebP, single-frame GIF, and non-image payloads.
pub fn is_animated_image(bytes: &[u8], mime: &str) -> bool {
    let ct = if mime.trim().is_empty() {
        None
    } else {
        Some(mime)
    };
    match detect_image_extension(bytes, ct) {
        Some("webp") => is_animated_webp(bytes),
        Some("gif") => is_animated_gif(bytes),
        _ => false,
    }
}

/// Decode a `data:image/...;base64,<payload>` URL directly in Rust without invoking CDP.
/// Enforces `max_bytes` both before and after base64 decoding to prevent excessive allocation.
pub fn decode_data_image_url(
    url: &str,
    max_bytes: usize,
) -> Result<(Vec<u8>, Option<String>), String> {
    let trimmed = url.trim();
    if trimmed.len() < 5 || !trimmed[..5].eq_ignore_ascii_case("data:") {
        return Err("Not a data: URL".to_string());
    }
    let rest = &trimmed[5..];
    let (meta, payload) = rest
        .split_once(',')
        .ok_or_else(|| "Malformed data: URL (missing comma separator)".to_string())?;

    let mut is_base64 = false;
    let mut mime: Option<String> = None;
    for (idx, part) in meta.split(';').enumerate() {
        let p = part.trim();
        if idx == 0 && !p.is_empty() && !p.eq_ignore_ascii_case("base64") {
            mime = Some(p.to_ascii_lowercase());
        } else if p.eq_ignore_ascii_case("base64") {
            is_base64 = true;
        }
    }

    if !is_base64 {
        return Err("Unsupported non-base64 data: image URL".to_string());
    }

    if let Some(m) = &mime {
        if !m.starts_with("image/") {
            return Err(format!("Non-image data: URL MIME type '{}'", m));
        }
    }

    // Fast pre-check before allocation (4 base64 chars -> 3 bytes)
    let non_ws_len = payload.bytes().filter(|b| !b.is_ascii_whitespace()).count();
    let estimated_bytes = (non_ws_len / 4).saturating_mul(3);
    if estimated_bytes > max_bytes.saturating_add(3) {
        return Err(format!(
            "data: image exceeds {} byte limit (estimated {} bytes)",
            max_bytes, estimated_bytes
        ));
    }

    let bytes = decode_base64(payload)?;
    if bytes.is_empty() {
        return Err("data: image decoded to 0 bytes".to_string());
    }
    if bytes.len() > max_bytes {
        return Err(format!(
            "data: image size {} bytes exceeds {} byte limit",
            bytes.len(),
            max_bytes
        ));
    }

    Ok((bytes, mime))
}

/// Convert a local filesystem path (absolute or relative, e.g. from `--data-dir ./cache`)
/// into a clean RFC 8089 `file:///` URI compatible with Orca's Markdown image renderer
/// (`file:///C:/Users/.../media/<sha256>.webp`).
/// Canonicalizes/absolutizes relative paths, strips Windows `\\?\` verbatim prefixes,
/// normalizes backslashes to `/`, and percent-encodes spaces, parentheses, `#`, `?`, `%`,
/// and non-ASCII UTF-8 bytes.
pub fn path_to_file_uri(path: &Path) -> String {
    let resolved = absolutize_local_path(path);
    let raw = resolved.to_string_lossy();
    let stripped = raw
        .strip_prefix(r"\\?\")
        .or_else(|| raw.strip_prefix("//?/"))
        .unwrap_or(&raw);
    let normalized = stripped.replace('\\', "/");

    let mut encoded_segments = Vec::new();
    let is_windows_drive = is_windows_drive_path(&normalized);

    for (idx, seg) in normalized.split('/').enumerate() {
        if idx == 0 && seg.is_empty() {
            // Leading '/' on POSIX absolute paths
            continue;
        }
        if idx == 0 && is_windows_drive {
            // Keep drive designator like `C:` unencoded
            encoded_segments.push(seg.to_string());
        } else {
            encoded_segments.push(percent_encode_uri_segment(seg));
        }
    }

    format!("file:///{}", encoded_segments.join("/"))
}

fn absolutize_local_path(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    let stripped = raw
        .strip_prefix(r"\\?\")
        .or_else(|| raw.strip_prefix("//?/"))
        .unwrap_or(&raw);
    let norm_preview = stripped.replace('\\', "/");

    // Preserve already-absolute Windows (`C:/...`) and POSIX (`/...`) paths directly.
    if path.is_absolute()
        || is_windows_drive_path(&norm_preview)
        || norm_preview.starts_with('/')
    {
        return PathBuf::from(stripped);
    }

    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    if let (Some(parent), Some(file_name)) = (path.parent(), path.file_name()) {
        if !parent.as_os_str().is_empty() {
            if let Ok(canon_parent) = fs::canonicalize(parent) {
                return canon_parent.join(file_name);
            }
        }
    }
    let joined = match std::env::current_dir() {
        Ok(cwd) => cwd.join(path),
        Err(_) => path.to_path_buf(),
    };
    normalize_lexical_path(&joined)
}

fn normalize_lexical_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn is_windows_drive_path(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

fn percent_encode_uri_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for &b in segment.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

/// Pure-Rust FIPS 180-4 SHA-256 returning a 64-character lowercase hex digest.
pub fn sha256_hex(data: &[u8]) -> String {
    let digest = sha256_bytes(data);
    let mut hex = String::with_capacity(64);
    for b in digest {
        hex.push_str(&format!("{:02x}", b));
    }
    hex
}

pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity((data.len() + 9 + 63) & !63);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            let j = i * 4;
            w[i] = u32::from_be_bytes([chunk[j], chunk[j + 1], chunk[j + 2], chunk[j + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}
