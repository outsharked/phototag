use anyhow::{bail, Context, Result};
use base64::Engine as _;
use serde::{Deserialize, Serialize};

use phototag_common::{TagContext, TagResponse};

use crate::config::ServerConfig;

/// A caption first, then the keywords chosen with it in mind. Chosen in a blind comparison on 50
/// library photos against the previous keyword-list prompt, a strict-vocabulary list, and a JSON
/// form with fixed setting/event lists (which forced wrong answers such as "concert" for a
/// conference). `{context}` is replaced with what the file says about the photo (folder, date),
/// or removed. The reply must be JSON with `caption` and `keywords`; a custom prompt must ask for
/// the same.
pub const DEFAULT_PROMPT: &str = r#"Look at this photo from a personal family/travel library.
{context}

Step 1: write one sentence describing who or what is in the photo, what is happening, and where.
Step 2: list 3 to 8 keywords someone would type into a search box to find this exact photo later. Use the setting, the event or occasion, the main subjects (people as "baby", "child", "family", "couple", "group", "crowd"; animals by species), and at most two activities. Each keyword is a lowercase, singular noun or noun phrase of at most two words, or a single -ing verb. Use one word per idea and the most common word for it. Never use colours, clothing, lighting, moods, "indoor", "outdoor", "people", or numbers.

Return JSON only: {"caption": "...", "keywords": ["...", "..."]}"#;

/// The reply format the model is held to (structured output).
fn reply_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "required": ["caption", "keywords"],
        "properties": {
            "caption": {"type": "string"},
            "keywords": {"type": "array", "items": {"type": "string"}, "maxItems": 8}
        }
    })
}

/// The prompt with `{context}` filled in from `ctx`, or that line removed.
pub fn render_prompt(template: &str, ctx: &TagContext) -> String {
    let mut facts = Vec::new();
    if let Some(f) = ctx.folder.as_deref().filter(|f| !f.is_empty()) {
        facts.push(format!("Folder: {f}."));
    }
    if let Some(t) = ctx.taken.as_deref().filter(|t| !t.is_empty()) {
        facts.push(format!("Taken: {t}."));
    }
    let line = if facts.is_empty() {
        String::new()
    } else {
        format!(
            "{} These are facts from the file; use them only to help with the event or place, \
             and never tag something you cannot see.",
            facts.join(" ")
        )
    };
    if line.is_empty() {
        template.replace("{context}\n", "").replace("{context}", "")
    } else {
        template.replace("{context}", &line)
    }
}

#[derive(Deserialize)]
struct Reply {
    #[serde(default)]
    caption: Option<String>,
    keywords: Vec<String>,
}

#[derive(Clone)]
pub struct GatewayClient {
    http: reqwest::Client,
    base_url: String,
    model: String,
    prompt: String,
}

impl GatewayClient {
    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn prompt(&self) -> &str {
        &self.prompt
    }

    pub fn new(config: &ServerConfig) -> Self {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(config.gateway_timeout_secs))
            .build()
            .expect("building reqwest client");
        Self {
            http,
            base_url: config.gateway_url.trim_end_matches('/').to_string(),
            model: config.gateway_model.clone(),
            prompt: config
                .prompt
                .clone()
                .unwrap_or_else(|| DEFAULT_PROMPT.to_string()),
        }
    }

    /// Asks the model about one image: a caption and cleaned keywords.
    pub async fn tag(
        &self,
        image_bytes: &[u8],
        content_type: &str,
        ctx: &TagContext,
    ) -> Result<TagResponse> {
        let b64 = base64::engine::general_purpose::STANDARD.encode(image_bytes);
        let data_url = format!("data:{content_type};base64,{b64}");

        let request = ChatRequest {
            model: &self.model,
            messages: vec![ChatMessage {
                role: "user",
                content: vec![
                    ContentPart::Text {
                        text: render_prompt(&self.prompt, ctx),
                    },
                    ContentPart::ImageUrl {
                        image_url: ImageUrl { url: data_url },
                    },
                ],
            }],
            // The same photo should get the same keywords every time.
            temperature: 0.0,
            response_format: ResponseFormat {
                kind: "json_schema",
                json_schema: JsonSchema {
                    name: "tags",
                    schema: reply_schema(),
                },
            },
        };

        let response = self
            .http
            .post(format!("{}/chat/completions", self.base_url))
            .json(&request)
            .send()
            .await
            .context("sending request to LLM gateway")?
            .error_for_status()
            .context("LLM gateway returned an error status")?;

        let parsed: ChatCompletionResponse = response
            .json()
            .await
            .context("parsing LLM gateway response as JSON")?;

        let content = parsed
            .choices
            .into_iter()
            .next()
            .context("LLM gateway response had no choices")?
            .message
            .content;

        let (raw_keywords, caption) =
            match serde_json::from_str::<Reply>(&strip_code_fence(content.trim())) {
                Ok(reply) => (reply.keywords, reply.caption),
                Err(_) => {
                    // A gateway that ignores response_format, or a custom prompt asking for a
                    // plain list: fall back to reading a list. A lone survivor there is far more
                    // likely a refusal fragment ("I'm sorry") than a one-keyword answer.
                    let list = parse_keywords(&content);
                    if list.len() < 2 {
                        bail!("no keywords could be parsed from LLM response: {content:?}");
                    }
                    (list, None)
                }
            };
        let keywords = crate::cleanup::clean_keywords(&raw_keywords);
        if keywords.is_empty() {
            bail!("no usable keywords in LLM response: {content:?}");
        }
        Ok(TagResponse {
            keywords,
            caption: caption.as_deref().and_then(crate::cleanup::clean_caption),
            raw: Some(content),
        })
    }
}

/// Best-effort heuristic parsing of free-text LLM output — not
/// adversarially robust. A short trailing conversational sign-off (e.g.
/// "Hope this helps!") can occasionally slip through `is_plausible_keyword`
/// as an extra spurious keyword alongside genuine ones, since a short
/// closing clause is structurally indistinguishable from a legitimate
/// short keyword. This is a known, accepted limitation: the damage is
/// bounded (one low-value extra word among otherwise-correct keywords,
/// not systematic corruption), and chasing every possible short
/// sign-off/preamble phrasing with more string heuristics is an unbounded
/// fight. If this becomes a real problem in practice, the better fix is
/// requesting structured/JSON output from the gateway rather than adding
/// more free-text parsing rules.
fn parse_keywords(raw: &str) -> Vec<String> {
    let unfenced = strip_code_fence(raw.trim());
    let unprefaced = strip_preamble(&unfenced);
    let trimmed = unprefaced.trim();

    // The model sometimes answers with a JSON array despite the prompt
    // asking for a plain comma-separated list; try that first.
    if let Ok(list) = serde_json::from_str::<Vec<String>>(trimmed) {
        return clean_keywords(list);
    }

    let cleaned = trimmed.trim_start_matches('[').trim_end_matches(']');

    let words: Vec<String> = if cleaned.contains(',') {
        // A comma-separated candidate can still carry a trailing chatty
        // sign-off glued on by a newline (e.g. "sunset\n\nLet me know if
        // you need anything else!"). Split each comma-delimited piece on
        // newlines too, so the real keyword and the leftover prose become
        // separate candidates instead of one fused, unusable string —
        // `is_plausible_keyword` then drops the prose fragment on its own
        // merits rather than taking the keyword down with it.
        cleaned
            .split(',')
            .flat_map(|piece| piece.lines())
            .map(|s| s.to_string())
            .collect()
    } else if cleaned.contains('\n') {
        cleaned.lines().map(strip_list_marker).collect()
    } else {
        vec![cleaned.to_string()]
    };

    clean_keywords(words)
}

/// Strips a ```` ``` ```` / ```` ```json ```` code fence, keeping only the
/// content between the fence markers (and discarding any surrounding prose)
/// if one is present.
fn strip_code_fence(text: &str) -> String {
    let Some(start) = text.find("```") else {
        return text.to_string();
    };
    let after_open = &text[start + 3..];

    // Skip an optional language tag (e.g. "json") right after the opening
    // fence, up to the end of that line.
    let after_lang = match after_open.find('\n') {
        Some(nl)
            if after_open[..nl]
                .trim()
                .chars()
                .all(|c| c.is_ascii_alphanumeric()) =>
        {
            &after_open[nl + 1..]
        }
        _ => after_open,
    };

    match after_lang.find("```") {
        Some(end) => after_lang[..end].trim().to_string(),
        None => after_lang.trim().to_string(),
    }
}

/// Strips a conversational lead-in like "Here are the keywords:" by taking
/// only the text after the last colon on the first line, when one is
/// present. Leaves colon-free text (the common case) untouched.
fn strip_preamble(text: &str) -> String {
    let first_line = text.lines().next().unwrap_or("");
    match first_line.rfind(':') {
        Some(colon_idx) => text[colon_idx + 1..].trim_start().to_string(),
        None => text.to_string(),
    }
}

/// Strips a leading list marker such as `1.`, `2)`, `-`, `*`, or `•` from a
/// single line of a newline-separated list.
fn strip_list_marker(line: &str) -> String {
    let trimmed = line.trim().trim_start_matches(['-', '*', '•']).trim();

    let digits_end = trimmed
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(trimmed.len());
    if digits_end > 0 {
        if let Some(rest) = trimmed[digits_end..]
            .strip_prefix('.')
            .or_else(|| trimmed[digits_end..].strip_prefix(')'))
        {
            return rest.trim().to_string();
        }
    }

    trimmed.to_string()
}

/// A real keyword is never more than this many characters — beyond this,
/// a candidate is a leftover prose fragment (preamble/sign-off), not a
/// word or short phrase.
const MAX_KEYWORD_LEN: usize = 40;

/// A real keyword is a word or a short phrase ("golden retriever"), never
/// a run of many words strung into a sentence.
const MAX_KEYWORD_WORDS: usize = 5;

fn clean_keywords(list: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    list.into_iter()
        .map(|k| normalize_keyword(&k))
        .filter(|k| !k.is_empty())
        .filter(|k| is_plausible_keyword(k))
        // Lowercased here rather than trusting the prompt: models still slip
        // in "DIY" or "Mediterranean landscape" now and then. After the
        // plausibility check, which looks at the model's own wording.
        .map(|k| k.to_lowercase())
        .filter(|k| seen.insert(k.clone()))
        .collect()
}

/// Trims whitespace, surrounding quote characters, and trailing sentence
/// punctuation (`.`, `!`, `?`) from a single candidate keyword.
fn normalize_keyword(raw: &str) -> String {
    raw.trim()
        .trim_matches(|c: char| c == '"' || c == '\'')
        .trim()
        .trim_end_matches(['.', '!', '?'])
        .trim()
        .to_string()
}

/// A structural backstop against leftover prose fragments (conversational
/// preambles/sign-offs the string-pattern heuristics above didn't catch,
/// or any other phrasing we haven't anticipated): a real keyword is a word
/// or short phrase, never multi-line and never sentence-length. Candidates
/// that fail this get dropped rather than corrupting the result — the
/// caller's `keywords.is_empty()` check still catches the case where
/// nothing plausible survives.
fn is_plausible_keyword(candidate: &str) -> bool {
    !candidate.contains(['\n', '\r'])
        && candidate.chars().count() <= MAX_KEYWORD_LEN
        && candidate.split_whitespace().count() <= MAX_KEYWORD_WORDS
}

#[derive(Serialize)]
struct ChatRequest<'a> {
    model: &'a str,
    messages: Vec<ChatMessage>,
    temperature: f32,
    response_format: ResponseFormat,
}

#[derive(Serialize)]
struct ResponseFormat {
    #[serde(rename = "type")]
    kind: &'static str,
    json_schema: JsonSchema,
}

#[derive(Serialize)]
struct JsonSchema {
    name: &'static str,
    schema: serde_json::Value,
}

#[derive(Serialize)]
struct ChatMessage {
    role: &'static str,
    content: Vec<ContentPart>,
}

#[derive(Serialize)]
#[serde(tag = "type")]
enum ContentPart {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "image_url")]
    ImageUrl { image_url: ImageUrl },
}

#[derive(Serialize)]
struct ImageUrl {
    url: String,
}

#[derive(Deserialize)]
struct ChatCompletionResponse {
    choices: Vec<Choice>,
}

#[derive(Deserialize)]
struct Choice {
    message: ChoiceMessage,
}

#[derive(Deserialize)]
struct ChoiceMessage {
    content: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_gets_the_files_facts_or_loses_the_line() {
        let ctx = TagContext {
            folder: Some("2014/Lisbon trip".into()),
            taken: Some("2014-07".into()),
        };
        let p = render_prompt(DEFAULT_PROMPT, &ctx);
        assert!(p.contains("Folder: 2014/Lisbon trip. Taken: 2014-07. These are facts"));
        assert!(!p.contains("{context}"));
        let p = render_prompt(DEFAULT_PROMPT, &TagContext::default());
        assert!(
            p.starts_with("Look at this photo from a personal family/travel library.\n\nStep 1")
        );
        assert!(!p.contains("Folder"));
    }

    #[test]
    fn parse_keywords_lowercases_and_dedupes_by_case() {
        assert_eq!(
            parse_keywords("DIY, Mediterranean Landscape, diy, beach"),
            vec!["diy", "mediterranean landscape", "beach"]
        );
    }

    #[test]
    fn parse_keywords_handles_comma_separated_text() {
        assert_eq!(
            parse_keywords("dog, beach, sunset"),
            vec!["dog", "beach", "sunset"]
        );
    }

    #[test]
    fn parse_keywords_handles_json_array() {
        assert_eq!(
            parse_keywords(r#"["dog", "beach", "sunset"]"#),
            vec!["dog", "beach", "sunset"]
        );
    }

    #[test]
    fn parse_keywords_dedupes_case_insensitively() {
        assert_eq!(parse_keywords("Dog, dog, DOG"), vec!["dog"]);
    }

    #[test]
    fn parse_keywords_drops_empty_entries() {
        assert_eq!(parse_keywords("dog, , beach,"), vec!["dog", "beach"]);
    }

    #[test]
    fn parse_keywords_strips_markdown_json_fence() {
        assert_eq!(
            parse_keywords("```json\n[\"dog\", \"beach\", \"sunset\"]\n```"),
            vec!["dog", "beach", "sunset"]
        );
    }

    #[test]
    fn parse_keywords_strips_plain_code_fence() {
        assert_eq!(
            parse_keywords("```\ndog, beach, sunset\n```"),
            vec!["dog", "beach", "sunset"]
        );
    }

    #[test]
    fn parse_keywords_handles_newline_separated_list() {
        assert_eq!(
            parse_keywords("dog\nbeach\nsunset"),
            vec!["dog", "beach", "sunset"]
        );
    }

    #[test]
    fn parse_keywords_handles_numbered_list() {
        assert_eq!(
            parse_keywords("1. dog\n2. beach\n3. sunset"),
            vec!["dog", "beach", "sunset"]
        );
    }

    #[test]
    fn parse_keywords_handles_bulleted_list() {
        assert_eq!(
            parse_keywords("- dog\n- beach\n- sunset"),
            vec!["dog", "beach", "sunset"]
        );
    }

    #[test]
    fn parse_keywords_strips_conversational_preamble() {
        assert_eq!(
            parse_keywords("Here are the keywords: dog, beach, sunset"),
            vec!["dog", "beach", "sunset"]
        );
    }

    #[test]
    fn parse_keywords_strips_conversational_preamble_before_newline_list() {
        assert_eq!(
            parse_keywords("Here are the keywords:\ndog\nbeach\nsunset"),
            vec!["dog", "beach", "sunset"]
        );
    }

    #[test]
    fn parse_keywords_strips_trailing_sentence_punctuation() {
        assert_eq!(
            parse_keywords("dog, beach, sunset."),
            vec!["dog", "beach", "sunset"]
        );
    }

    #[test]
    fn parse_keywords_drops_trailing_conversational_sign_off() {
        assert_eq!(
            parse_keywords(
                "Keywords: dog, beach, sunset\n\nLet me know if you need anything else!"
            ),
            vec!["dog", "beach", "sunset"]
        );
    }

    #[test]
    fn parse_keywords_drops_overlong_candidate() {
        assert_eq!(
            parse_keywords(
                "dog, beach, this is a very long sentence fragment that is not a real keyword at all"
            ),
            vec!["dog", "beach"]
        );
    }

    // The plausibility filter alone can't distinguish a short refusal/hedge
    // opener from a genuinely short keyword — both survive `parse_keywords`
    // as a single candidate here. It's `GatewayClient::tag`'s fallback
    // `list.len() < 2` check that turns this single leftover fragment into a bailed
    // error rather than a bogus result; see the
    // `errors_on_apology_refusal_response` / `errors_on_unfortunately_refusal_response`
    // integration tests in `tests/llm_client.rs`.
    #[test]
    fn parse_keywords_reduces_apology_refusal_to_single_fragment() {
        assert_eq!(
            parse_keywords("I'm sorry, but I cannot help with that request as it violates policy."),
            vec!["i'm sorry"]
        );
    }

    #[test]
    fn parse_keywords_reduces_unfortunately_refusal_to_single_fragment() {
        assert_eq!(
            parse_keywords(
                "Unfortunately, I am not able to process this image due to content policy restrictions."
            ),
            vec!["unfortunately"]
        );
    }
}
