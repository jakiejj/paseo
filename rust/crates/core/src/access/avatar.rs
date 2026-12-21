//! Account avatars, stored as files like the TS daemon's
//! (`packages/server/src/server/access/internal/avatars.ts`): one image per
//! account under `<home>/accounts/avatars/<sha256(account id)>.bin`, never in
//! SQLite. The revision is derived from the image, so a stored file is the
//! whole state.

use std::path::{Path, PathBuf};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use sha2::{Digest, Sha256};

/// Largest image accepted, in bytes (TS `MAX_SQUARE_IMAGE_BYTES`).
pub const MAX_BYTES: usize = 512 * 1024;
/// Largest width and height accepted, in pixels.
pub const MAX_DIMENSION: u32 = 1024;

/// A validated image: its bytes (an ICO's PNG frame unwrapped) and mime type.
#[derive(Debug, Clone, PartialEq)]
pub struct Image {
    pub bytes: Vec<u8>,
    pub mime_type: &'static str,
}

impl Image {
    pub fn base64(&self) -> String {
        STANDARD.encode(&self.bytes)
    }

    /// `custom:<sha256(mime \0 base64)>`, as TS `computeAvatarRevision`.
    pub fn revision(&self) -> String {
        let mut h = Sha256::new();
        h.update(self.mime_type.as_bytes());
        h.update([0]);
        h.update(self.base64().as_bytes());
        format!("custom:{}", hex::encode(h.finalize()))
    }
}

pub fn path(home: &Path, account_id: &str) -> PathBuf {
    let name = hex::encode(Sha256::digest(account_id.as_bytes()));
    home.join("accounts")
        .join("avatars")
        .join(format!("{name}.bin"))
}

/// Decode an upload: canonical base64 of a square PNG, JPEG, GIF, WebP or
/// ICO (with a PNG frame) image up to [`MAX_BYTES`] and [`MAX_DIMENSION`].
pub fn decode_upload(data: &str) -> Result<Image, String> {
    let canonical = data.len().is_multiple_of(4)
        && data
            .trim_end_matches('=')
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
        && data.len() - data.trim_end_matches('=').len() <= 2;
    let bytes = canonical
        .then(|| STANDARD.decode(data).ok())
        .flatten()
        .ok_or("Avatar data must be canonical base64")?;
    validate(bytes)
}

/// Check an image as TS `validateSquareImage` does.
pub fn validate(bytes: Vec<u8>) -> Result<Image, String> {
    if bytes.is_empty() || bytes.len() > MAX_BYTES {
        return Err(format!("Avatar must be {} KB or smaller", MAX_BYTES / 1024));
    }
    let sniffed = sniff(&bytes).ok_or("Unsupported or invalid avatar file")?;
    let (bytes, mime_type) = match sniffed {
        "image/x-icon" => match ico_png_frame(&bytes) {
            Some(frame) => (frame.to_vec(), "image/png"),
            None => (bytes, sniffed),
        },
        _ => (bytes, sniffed),
    };
    match dimensions(&bytes, mime_type) {
        Some((w, h)) if w > 0 && w == h && w <= MAX_DIMENSION => Ok(Image { bytes, mime_type }),
        _ => Err(format!(
            "Avatar must be a square image up to {MAX_DIMENSION}×{MAX_DIMENSION}"
        )),
    }
}

/// Read a stored avatar; `None` when there is none or it no longer validates.
pub fn read(home: &Path, account_id: &str) -> std::io::Result<Option<Image>> {
    match std::fs::read(path(home, account_id)) {
        Ok(bytes) => Ok(validate(bytes).ok()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Store `image` as the account's avatar, or remove it (`None`).
pub fn write(home: &Path, account_id: &str, image: Option<&Image>) -> std::io::Result<()> {
    let target = path(home, account_id);
    match image {
        Some(image) => {
            if let Some(dir) = target.parent() {
                crate::fsutil::private_dir(dir)?;
            }
            crate::fsutil::write_private(&target, &image.bytes)
        }
        None => match std::fs::remove_file(&target) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        },
    }
}

const PNG_SIGNATURE: [u8; 8] = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];

fn u16_le(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from(u16::from_le_bytes(
        b.get(at..at + 2)?.try_into().ok()?,
    )))
}

fn u16_be(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from(u16::from_be_bytes(
        b.get(at..at + 2)?.try_into().ok()?,
    )))
}

fn u32_le(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn u32_be(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// The mime type from the magic bytes (TS `sniffMimeType`), never SVG.
fn sniff(b: &[u8]) -> Option<&'static str> {
    if b.starts_with(&PNG_SIGNATURE) {
        return Some("image/png");
    }
    if b.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("image/jpeg");
    }
    if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if b.len() >= 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if b.len() >= 22 && u16_le(b, 0) == Some(0) && u16_le(b, 2) == Some(1) && u16_le(b, 4)? > 0 {
        return Some("image/x-icon");
    }
    None
}

/// The largest PNG-encoded frame of an ICO container.
fn ico_png_frame(b: &[u8]) -> Option<&[u8]> {
    let count = usize::try_from(u16_le(b, 4)?).ok()?;
    let mut best: Option<(&[u8], u32)> = None;
    for i in 0..count {
        let entry = 6 + i * 16;
        if entry + 16 > b.len() {
            break;
        }
        let width = match b[entry] {
            0 => 256,
            w => u32::from(w),
        };
        let size = usize::try_from(u32_le(b, entry + 8)?).ok()?;
        let offset = usize::try_from(u32_le(b, entry + 12)?).ok()?;
        let Some(frame) = offset.checked_add(size).and_then(|end| b.get(offset..end)) else {
            continue;
        };
        if frame.starts_with(&PNG_SIGNATURE) && best.is_none_or(|(_, w)| width > w) {
            best = Some((frame, width));
        }
    }
    best.map(|(frame, _)| frame)
}

/// Width and height (TS `getImageDimensions`). An ICO without a PNG frame is
/// trusted to be square.
fn dimensions(b: &[u8], mime_type: &str) -> Option<(u32, u32)> {
    match mime_type {
        "image/png" if b.len() >= 24 => Some((u32_be(b, 16)?, u32_be(b, 20)?)),
        "image/jpeg" => jpeg_dimensions(b),
        "image/gif" if b.len() >= 10 => Some((u16_le(b, 6)?, u16_le(b, 8)?)),
        "image/webp" if b.len() >= 30 => match &b[12..16] {
            b"VP8 " => Some((u16_le(b, 26)? & 0x3fff, u16_le(b, 28)? & 0x3fff)),
            b"VP8L" => {
                let bits = u32_le(b, 21)?;
                Some(((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1))
            }
            _ => None,
        },
        "image/x-icon" => Some((1, 1)),
        _ => None,
    }
}

fn jpeg_dimensions(b: &[u8]) -> Option<(u32, u32)> {
    let mut at = 2;
    while at + 8 < b.len() {
        if b[at] != 0xff {
            at += 1;
            continue;
        }
        let marker = b[at + 1];
        if (0xc0..=0xc2).contains(&marker) {
            return Some((u16_be(b, at + 7)?, u16_be(b, at + 5)?));
        }
        at += 2 + usize::try_from(u16_be(b, at + 2)?).ok()?;
    }
    None
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A PNG header claiming `w`×`h`; enough for validation.
    pub(crate) fn png(w: u32, h: u32) -> Vec<u8> {
        let mut b = PNG_SIGNATURE.to_vec();
        b.extend_from_slice(&[0, 0, 0, 13]);
        b.extend_from_slice(b"IHDR");
        b.extend_from_slice(&w.to_be_bytes());
        b.extend_from_slice(&h.to_be_bytes());
        b.extend_from_slice(&[8, 6, 0, 0, 0]);
        b
    }

    #[test]
    fn square_images_validate_and_others_are_refused() {
        let ok = validate(png(64, 64)).expect("a square PNG");
        assert_eq!(ok.mime_type, "image/png");
        assert!(ok.revision().starts_with("custom:"));
        assert!(validate(png(64, 32)).is_err());
        assert!(validate(png(2048, 2048)).is_err());
        assert!(validate(b"<svg xmlns='http://www.w3.org/2000/svg'/>".to_vec()).is_err());
        assert!(validate(vec![0; MAX_BYTES + 1]).is_err());
    }

    #[test]
    fn uploads_must_be_canonical_base64() {
        let data = STANDARD.encode(png(8, 8));
        assert!(decode_upload(&data).is_ok());
        assert!(decode_upload(&format!("{data}\n")).is_err());
        assert!(decode_upload(&format!("-{}", &data[1..])).is_err());
    }

    #[test]
    fn an_ico_serves_its_largest_png_frame() {
        let frame = png(32, 32);
        let mut ico = vec![0, 0, 1, 0, 1, 0];
        ico.extend_from_slice(&[32, 32, 0, 0, 1, 0, 32, 0]);
        ico.extend_from_slice(&u32::try_from(frame.len()).unwrap_or(0).to_le_bytes());
        ico.extend_from_slice(&22u32.to_le_bytes());
        ico.extend_from_slice(&frame);
        let image = validate(ico).expect("an ICO with a PNG frame");
        assert_eq!(image.mime_type, "image/png");
        assert_eq!(image.bytes, frame);
    }
}
