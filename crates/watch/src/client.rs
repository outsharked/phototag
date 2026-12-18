use std::path::Path;

use anyhow::{bail, Context, Result};
use phototag_common::{FacesResponse, TagContext, TagResponse, TranscribeResponse};

/// phototag-server refused the image itself (HTTP 422, e.g. a format it
/// can't decode), or a recording has nothing to transcribe. Retrying won't help;
/// the file is marked `skipped`.
#[derive(Debug)]
pub struct UnprocessableImage(pub String);

impl std::fmt::Display for UnprocessableImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "phototag-server can't process this image: {}", self.0)
    }
}

impl std::error::Error for UnprocessableImage {}

/// phototag-server can't be reached, or is too old to find faces: no fault of the file being sent.
#[derive(Debug)]
pub struct ServerUnavailable(pub String);

impl std::fmt::Display for ServerUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "phototag-server can't find faces now: {}", self.0)
    }
}

impl std::error::Error for ServerUnavailable {}

#[derive(Clone)]
pub struct TaggerClient {
    http: reqwest::Client,
    server_url: String,
}

impl TaggerClient {
    pub fn new(server_url: String) -> Self {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(180))
            .build()
            .expect("building reqwest client");
        Self { http, server_url }
    }

    /// Sends the image, with what the file says about it as context; returns the cleaned
    /// keywords, the caption (if any) and the model's raw reply.
    pub async fn tag_image(&self, path: &Path, ctx: &TagContext) -> Result<TagResponse> {
        let bytes = tokio::fs::read(path)
            .await
            .with_context(|| format!("reading {}", path.display()))?;
        let content_type = content_type_for(path);
        let mut url =
            reqwest::Url::parse(&format!("{}/tag", self.server_url.trim_end_matches('/')))
                .with_context(|| format!("bad server URL {}", self.server_url))?;
        {
            let mut q = url.query_pairs_mut();
            if let Some(f) = &ctx.folder {
                q.append_pair("folder", f);
            }
            if let Some(t) = &ctx.taken {
                q.append_pair("taken", t);
            }
        }
        if url.query() == Some("") {
            url.set_query(None);
        }

        let response = self
            .http
            .post(url.clone())
            .header(reqwest::header::CONTENT_TYPE, content_type)
            .body(bytes)
            .send()
            .await
            .with_context(|| format!("POST {url}"))?;

        if response.status() == reqwest::StatusCode::UNPROCESSABLE_ENTITY {
            let body = response.text().await.unwrap_or_default();
            return Err(UnprocessableImage(body).into());
        }
        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            bail!("phototag-server returned {status}: {body}");
        }

        response
            .json()
            .await
            .context("parsing phototag-server response")
    }

    /// The faces in an image. Fails with [`UnprocessableImage`] when the server can't read it, and
    /// with [`ServerUnavailable`] when the server is what's wrong.
    pub async fn find_faces(&self, image: Vec<u8>) -> Result<FacesResponse> {
        use reqwest::StatusCode;
        let url = format!("{}/faces", self.server_url.trim_end_matches('/'));
        let response = match self.http.post(&url).body(image).send().await {
            Ok(r) => r,
            Err(e) if e.is_connect() => {
                return Err(ServerUnavailable(format!("{:#}", anyhow::Error::new(e))).into())
            }
            Err(e) => return Err(e).with_context(|| format!("POST {url}")),
        };
        let status = response.status();
        if status.is_success() {
            return response
                .json()
                .await
                .context("parsing phototag-server response");
        }
        let body = response.text().await.unwrap_or_default();
        match status {
            StatusCode::UNPROCESSABLE_ENTITY | StatusCode::PAYLOAD_TOO_LARGE => {
                Err(UnprocessableImage(body).into())
            }
            StatusCode::NOT_FOUND
            | StatusCode::BAD_GATEWAY
            | StatusCode::SERVICE_UNAVAILABLE
            | StatusCode::GATEWAY_TIMEOUT => {
                Err(ServerUnavailable(format!("{url} answered {status}")).into())
            }
            _ => bail!("phototag-server returned {status}: {body}"),
        }
    }

    /// Sends a 16 kHz mono WAV; returns the subtitles (`srt: None` when there's no speech, or with
    /// `skip_music` when it's `music`).
    pub async fn transcribe(&self, wav: Vec<u8>, skip_music: bool) -> Result<TranscribeResponse> {
        let url = format!(
            "{}/transcribe?skip_music={skip_music}",
            self.server_url.trim_end_matches('/')
        );
        let response = self
            .http
            .post(&url)
            .header(reqwest::header::CONTENT_TYPE, "audio/wav")
            .body(wav)
            // Long recordings: the server allows whisper 10 minutes.
            .timeout(std::time::Duration::from_secs(660))
            .send()
            .await
            .with_context(|| format!("POST {url}"))?;
        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            bail!("phototag-server returned {status}: {body}");
        }
        response
            .json()
            .await
            .context("parsing phototag-server response")
    }
}
fn content_type_for(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase()
        .as_str()
    {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "tif" | "tiff" => "image/tiff",
        "webp" => "image/webp",
        "heic" => "image/heic",
        _ => "application/octet-stream",
    }
}
