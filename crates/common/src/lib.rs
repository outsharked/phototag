use serde::{Deserialize, Serialize};

/// Response body for `phototag-server`'s `POST /tag`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagResponse {
    /// Cleaned keywords, ready to write to the file.
    pub keywords: Vec<String>,
    /// A one-sentence description of the photo, when the model gave one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
    /// The model's reply as received, so keywords can be re-derived later
    /// without asking the model again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw: Option<String>,
}

/// Facts about the file sent with `POST /tag` as query parameters, used as
/// context in the prompt (never tagged on their own).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagContext {
    /// The folder the photo is in, relative to its library root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    /// When it was taken: `YYYY-MM` (or `YYYY`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub taken: Option<String>,
}

/// Response body for `phototag-server`'s `GET /config`: the settings that
/// shape tagging, shown read-only in phototag-watch's UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerInfo {
    pub model: String,
    pub max_edge: u32,
    pub prompt: String,
    /// True when the server can transcribe audio (`POST /transcribe`).
    #[serde(default)]
    pub transcribe: bool,
    /// True when the server can find faces (`POST /faces`).
    #[serde(default)]
    pub faces: bool,
}

/// `POST /transcribe`'s reply: the speech in a 16 kHz mono WAV.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TranscribeResponse {
    /// SubRip subtitles; `None` when no speech was found.
    pub srt: Option<String>,
    /// The words alone, one segment per line (empty when no speech).
    pub text: String,
    /// The language whisper detected, e.g. "english".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// It is music and the request said to skip that (`?skip_music=true`): not transcribed.
    #[serde(default)]
    pub music: bool,
}

/// `POST /faces`'s reply: the faces found in a photo.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FacesResponse {
    /// The models that made the embeddings. Embeddings from different models can't be compared.
    pub model: String,
    /// The photo's size in pixels, the right way up (after its EXIF orientation).
    pub width: u32,
    pub height: u32,
    /// Best first.
    pub faces: Vec<FoundFace>,
}

/// One face. Positions are fractions (0 to 1) of the photo the right way up, from its top left.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FoundFace {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    /// The detector's confidence, 0 to 1.
    pub score: f32,
    /// Eyes, nose tip and mouth corners, in the detector's order.
    pub landmarks: [[f32; 2]; 5],
    /// 128 numbers, unit length: the cosine similarity of two faces' embeddings says how alike
    /// they are.
    pub embedding: Vec<f32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tag_response_round_trips_through_json() {
        let original = TagResponse {
            keywords: vec!["dog".to_string(), "beach".to_string()],
            caption: Some("A dog on a beach.".to_string()),
            raw: None,
        };
        let json = serde_json::to_string(&original).unwrap();
        let parsed: TagResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, original);
    }

    #[test]
    fn tag_response_from_an_older_server_has_no_caption() {
        let parsed: TagResponse = serde_json::from_str(r#"{"keywords":["dog"]}"#).unwrap();
        assert_eq!(parsed.caption, None);
        assert_eq!(parsed.raw, None);
    }
}
