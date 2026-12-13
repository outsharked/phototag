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
    /// ~10k image tokens and can exhaust GPU memory, while keywords come out
    /// the same at ~1080p (tested on 28 photos: 720p was 2x faster but
    /// sometimes swapped the setting, e.g. "shoreline", for a texture). 0 sends
    /// images unchanged.
    #[arg(long, env = "PHOTOTAG_MAX_EDGE", default_value_t = 1920)]
    pub max_edge: u32,

    /// Overrides the built-in keyword-extraction prompt.
    #[arg(long, env = "PHOTOTAG_PROMPT")]
    pub prompt: Option<String>,
}
