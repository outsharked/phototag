//! Thumbnails and previews, generated on demand and cached on local disk.
//!
//! Cache names include the file's mtime and size, so an edited photo gets a
//! fresh image; older entries for the same id are removed when a new one is
//! written. At most two images are generated at once so a page of
//! thumbnails can't swamp the CPU (or the photo share).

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
    let (mut img, orientation) = match decode_image(source) {
        Ok(decoded) => decoded,
        // Video, audio with cover art, or a photo format the image crate lacks (HEIC).
        Err(e) => match ffmpeg_frame(source) {
            Ok(frame) => (frame, image::metadata::Orientation::NoTransforms),
            Err(_) => return Err(e),
        },
    };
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

/// Decodes a photo; fails fast, without reading the file, when the header isn't an image's.
fn decode_image(source: &Path) -> Result<(DynamicImage, image::metadata::Orientation)> {
    let reader = ImageReader::open(source)
        .with_context(|| format!("reading {}", source.display()))?
        .with_guessed_format()?;
    if reader.format().is_none() {
        anyhow::bail!("unsupported image format");
    }
    let mut decoder = reader.into_decoder().context("unsupported image format")?;
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let img = DynamicImage::from_decoder(decoder).context("decoding image")?;
    Ok((img, orientation))
}

/// One frame from `source` via ffmpeg: a second in (past a fade from black), or the first
/// frame of a shorter clip. ffmpeg turns the picture upright itself.
fn ffmpeg_frame(source: &Path) -> Result<DynamicImage> {
    for seek in [Some("1"), None] {
        let mut c = std::process::Command::new("ffmpeg");
        c.args(["-nostdin", "-v", "error"]);
        if let Some(s) = seek {
            c.args(["-ss", s]);
        }
        let out = c
            .arg("-i")
            .arg(source)
            .args([
                "-map",
                "0:v:0",
                "-frames:v",
                "1",
                "-f",
                "image2pipe",
                "-c:v",
                "png",
                "-",
            ])
            .stdin(std::process::Stdio::null())
            .output()
            .context("running ffmpeg")?;
        if out.status.success() && !out.stdout.is_empty() {
            return image::load_from_memory_with_format(&out.stdout, image::ImageFormat::Png)
                .context("decoding ffmpeg's frame");
        }
    }
    anyhow::bail!("ffmpeg found no picture in {}", source.display())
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

/// Shown in place of a file with no picture to show (silent audio, an undecodable photo).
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

    /// Needs ffmpeg; skipped where it isn't installed.
    #[tokio::test]
    async fn a_video_gets_a_frame_as_its_thumbnail() {
        if std::process::Command::new("ffmpeg")
            .arg("-version")
            .output()
            .is_err()
        {
            eprintln!("ffmpeg not installed: skipping");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        for (name, secs) in [("long.mp4", "3"), ("blink.mp4", "0.4")] {
            let src = dir.path().join(name);
            assert!(std::process::Command::new("ffmpeg")
                .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
                .arg(format!("color=c=red:s=640x360:d={secs}"))
                .arg(&src)
                .status()
                .unwrap()
                .success());
            let t = Thumbnailer::new(dir.path().join("cache"));
            let bytes = t.get(Kind::Thumb, 3, &src, 1, 1).await.unwrap();
            let img = image::load_from_memory(&bytes).unwrap().to_rgb8();
            assert_eq!((img.width(), img.height()), (320, 180), "{name}");
            let px = img.get_pixel(160, 90);
            assert!(px[0] > 200 && px[1] < 60, "{name}: a red frame, got {px:?}");
        }
    }
}
