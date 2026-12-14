use clap::Parser;

#[derive(Debug, Clone, Parser)]
#[command(name = "phototag-server")]
pub struct ServerConfig {
    /// Address to bind the HTTP server to.
    #[arg(long, env = "PHOTOTAG_LISTEN_ADDR", default_value = "0.0.0.0:8080")]
    pub listen_addr: String,

    /// Base URL of an OpenAI-compatible chat-completions gateway, e.g.
    /// `http://gateway:8080/v1` — `/chat/completions` is appended.
    #[arg(long, env = "PHOTOTAG_GATEWAY_URL")]
    pub gateway_url: String,

    /// Model name to send in the chat-completion request.
    #[arg(long, env = "PHOTOTAG_GATEWAY_MODEL")]
    pub gateway_model: String,

    /// Request timeout, in seconds. Generous by default since the gateway
    /// may need to wake a sleeping GPU host before it can respond.
    #[arg(long, env = "PHOTOTAG_GATEWAY_TIMEOUT_SECS", default_value_t = 120)]
    pub gateway_timeout_secs: u64,

    /// Longest edge, in pixels, an image is downscaled to before it is sent
    /// to the model (aspect ratio kept, EXIF orientation applied, re-encoded
    /// as JPEG). Vision models' cost grows with pixel count: a 12 MP photo is
    /// ~10k image tokens and can exhaust GPU memory. In a 50-photo comparison
    /// with Qwen3-VL, 1280 and 1024 px were ~40% faster than 1920 and gave the
    /// same keywords about three times in four, the rest mostly synonyms; 720 px
    /// sometimes swapped the setting for a texture. 0 sends images unchanged.
    #[arg(long, env = "PHOTOTAG_MAX_EDGE", default_value_t = 1920)]
    pub max_edge: u32,

    /// Overrides the built-in prompt. It must ask for JSON of the form
    /// `{"caption": "...", "keywords": ["...", ...]}` (a plain comma-separated
    /// list also works, without a caption); `{context}` is replaced with the
    /// photo's folder and date when known.
    #[arg(long, env = "PHOTOTAG_PROMPT")]
    pub prompt: Option<String>,

    /// Base URL of a whisper.cpp server (or a gateway passing requests through to one), e.g.
    /// `http://gateway:8080/whisper`; `/inference` is appended. Unset: `POST /transcribe`
    /// answers 501. Turn on the server's voice-activity detection (`--vad`), or silence and
    /// music come back as invented text.
    #[arg(long, env = "PHOTOTAG_WHISPER_URL")]
    pub whisper_url: Option<String>,

    /// Seconds to wait for a transcription (whisper.cpp on a GPU does an hour of audio in about
    /// a minute).
    #[arg(long, env = "PHOTOTAG_WHISPER_TIMEOUT_SECS", default_value_t = 600)]
    pub whisper_timeout_secs: u64,
}
