//! Prompt images saved as uploaded files, so a `user_message` names its images
//! instead of holding their bytes (TS `writeUploadedImage` in
//! packages/server/src/server/file-upload/index.ts).
//!
//! Each image lands in `$PASEO_RS_HOME/uploads/upload_<id>/image.<subtype>`.
//! These dirs are history and stay: the staged-upload sweep
//! (workspaces `fileops::sweep_staged`) removes only `upl_*` dirs.

use std::path::Path;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use serde_json::{Value, json};

use crate::runtime::Image;

/// Save `image` and return the record the `user_message` keeps:
/// `{id, fileName, mimeType, size, path}`, as TS's `UploadedImage`.
async fn save(home: &Path, image: &Image) -> anyhow::Result<Value> {
    let bytes = B64.decode(image.base64.trim())?;
    let id = format!("upload_{}", paseo_core::ids::secret(16));
    let subtype: String = image
        .mime
        .split('/')
        .nth(1)
        .unwrap_or_default()
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect();
    let file_name = format!(
        "image.{}",
        if subtype.is_empty() { "bin" } else { &subtype }
    );
    let dir = home.join("uploads").join(&id);
    let path = dir.join(&file_name);
    tokio::fs::create_dir_all(&dir).await?;
    tokio::fs::write(&path, &bytes).await?;
    Ok(json!({
        "id": id,
        "fileName": file_name,
        "mimeType": image.mime,
        "size": bytes.len(),
        "path": path.to_string_lossy(),
    }))
}

// Keep the provider payload intact. Only the queue and timeline need the file references.
pub(crate) async fn save_all(home: &Path, images: &[Image]) -> anyhow::Result<Vec<Value>> {
    let mut saved = Vec::with_capacity(images.len());
    for image in images {
        saved.push(save(home, image).await?);
    }
    Ok(saved)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn saves_an_inline_image_as_an_uploaded_file() {
        let home = tempfile::tempdir().unwrap();
        let bytes = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
        let image = Image {
            mime: "image/png".into(),
            base64: B64.encode(bytes),
        };
        let record = save(home.path(), &image).await.unwrap();
        let id = record["id"].as_str().unwrap();
        assert!(id.starts_with("upload_"));
        assert_eq!(record["fileName"], "image.png");
        assert_eq!(record["mimeType"], "image/png");
        assert_eq!(record["size"], bytes.len());
        let path = home.path().join("uploads").join(id).join("image.png");
        assert_eq!(record["path"], path.to_string_lossy().as_ref());
        assert_eq!(std::fs::read(path).unwrap(), bytes);
    }

    #[tokio::test]
    async fn names_the_file_from_the_mime_subtype() {
        let home = tempfile::tempdir().unwrap();
        let svg = Image {
            mime: "image/svg+xml".into(),
            base64: B64.encode("<svg/>"),
        };
        let odd = Image {
            mime: "image".into(),
            base64: B64.encode("x"),
        };
        let saved = save_all(home.path(), &[svg, odd]).await.unwrap();
        assert_eq!(saved[0]["fileName"], "image.svgxml");
        assert_eq!(saved[1]["fileName"], "image.bin");
    }

    #[tokio::test]
    async fn rejects_invalid_base64() {
        let home = tempfile::tempdir().unwrap();
        let bad = Image {
            mime: "image/png".into(),
            base64: "not base64!".into(),
        };
        assert!(save_all(home.path(), &[bad]).await.is_err());
    }
}
