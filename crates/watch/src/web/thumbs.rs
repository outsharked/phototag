//! Thumbnails and previews, generated on demand and cached on local disk.
//!
//! Cache names include the file's mtime and size, so an edited photo gets a
//! fresh image; older entries for the same id are removed when a new one is
//! written. At most two images are generated at once so a page of
//! thumbnails can't swamp the CPU (or the photo share).

use std::io::Cursor;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use image::{codecs::jpeg::JpegEncoder, DynamicImage, ImageDecoder, ImageReader};
use tokio::sync::Semaphore;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Thumb,
    Preview,
}

impl Kind {
    fn dir(self) -> &'static str {
        match self {
            Kind::Thumb => "thumb",
            Kind::Preview => "preview",
        }
    }

    fn edge(self) -> u32 {
        match self {
            Kind::Thumb => 320,
            Kind::Preview => 1600,
        }
    }

    fn quality(self) -> u8 {
        match self {
            Kind::Thumb => 80,
            Kind::Preview => 85,
        }
    }
}

pub struct Thumbnailer {
    cache_dir: PathBuf,
    permits: Semaphore,
}

impl Thumbnailer {
    pub fn new(cache_dir: PathBuf) -> Thumbnailer {
        Thumbnailer {
            cache_dir,
            permits: Semaphore::new(2),
        }
    }

    fn cache_path(&self, kind: Kind, id: i64, mtime: i64, size: u64) -> PathBuf {
        self.cache_dir
            .join(kind.dir())
            .join(format!("{id}-{mtime}-{size}.jpg"))
    }

    /// The cached JPEG for `source`, generating it first if needed.
    pub async fn get(
        &self,
        kind: Kind,
        id: i64,
        source: &Path,
        mtime: i64,
        size: u64,
    ) -> Result<Vec<u8>> {
        let cached = self.cache_path(kind, id, mtime, size);
        if let Ok(bytes) = tokio::fs::read(&cached).await {
            return Ok(bytes);
        }
        let _permit = self.permits.acquire().await?;
        // Another request may have made it while we waited.
        if let Ok(bytes) = tokio::fs::read(&cached).await {
            return Ok(bytes);
        }
        let source = source.to_path_buf();
        let bytes = tokio::task::spawn_blocking(move || render(&source, kind))
            .await
            .context("thumbnail task panicked")??;
        if let Err(e) = store(&cached, id, &bytes) {
            tracing::warn!(path = %cached.display(), "can't cache thumbnail: {e:#}");
        }
        Ok(bytes)
    }
}

fn render(source: &Path, kind: Kind) -> Result<Vec<u8>> {
    let data = std::fs::read(source).with_context(|| format!("reading {}", source.display()))?;
    let mut decoder = ImageReader::new(Cursor::new(data))
        .with_guessed_format()?
        .into_decoder()
        .context("unsupported image format")?;
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut img = DynamicImage::from_decoder(decoder).context("decoding image")?;
    let edge = kind.edge();
    if img.width().max(img.height()) > edge {
        img = match kind {
            // Fast and good enough at this size.
            Kind::Thumb => img.thumbnail(edge, edge),
            Kind::Preview => img.resize(edge, edge, image::imageops::FilterType::CatmullRom),
        };
    }
    img.apply_orientation(orientation);
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, kind.quality()).encode_image(&img.to_rgb8())?;
    Ok(out)
}

/// Writes atomically and removes older entries for the same id.
fn store(path: &Path, id: i64, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().context("cache path has no parent")?;
    std::fs::create_dir_all(dir)?;
    let prefix = format!("{id}-");
    for entry in std::fs::read_dir(dir)?.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with(&prefix) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Shown in place of a photo that can't be decoded (e.g. HEIC).
pub const PLACEHOLDER_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 320 240"><rect width="320" height="240" fill="#e6e6e9"/><text x="160" y="126" font-family="sans-serif" font-size="16" fill="#7a7a80" text-anchor="middle">no preview</text></svg>"##;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn generates_once_then_serves_from_cache_and_replaces_stale() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("a.jpg");
        image::RgbImage::new(1000, 500).save(&src).unwrap();
        let t = Thumbnailer::new(dir.path().join("cache"));

        let bytes = t.get(Kind::Thumb, 7, &src, 1, 10).await.unwrap();
        let img = image::load_from_memory(&bytes).unwrap();
        assert_eq!((img.width(), img.height()), (320, 160));
        let cached = t.cache_path(Kind::Thumb, 7, 1, 10);
        assert!(cached.exists());

        // Served from cache even if the source disappears.
        std::fs::remove_file(&src).unwrap();
        assert_eq!(t.get(Kind::Thumb, 7, &src, 1, 10).await.unwrap(), bytes);

        // A changed file (new mtime) regenerates and drops the old entry.
        image::RgbImage::new(100, 100).save(&src).unwrap();
        t.get(Kind::Thumb, 7, &src, 2, 20).await.unwrap();
        assert!(!cached.exists());
        assert!(t.cache_path(Kind::Thumb, 7, 2, 20).exists());
    }

    #[tokio::test]
    async fn undecodable_source_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("a.heic");
        std::fs::write(&src, b"not an image").unwrap();
        let t = Thumbnailer::new(dir.path().join("cache"));
        assert!(t.get(Kind::Preview, 1, &src, 1, 1).await.is_err());
    }
}
