//! Single-chapter synthesis schema, prompt builders, request formatting, and JSON parsing.
//!
//! Enforces strict Rust/serde validation on every model response and always supports
//! fallback JSON extraction from fenced code blocks or balanced `{...}` objects.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::diagnostics::to_ascii_safe;
use crate::epub::Chapter;
use crate::routes::{ResponseFormatMode, RouteEndpoint};

/// Default maximum chapter text length (in characters) sent in one prompt.
pub const DEFAULT_MAX_CHAPTER_CHARS: usize = 60_000;

/// Maximum characters of a failed assistant reply echoed back in a retry correction prompt.
const MAX_RETRY_ASSISTANT_ECHO_CHARS: usize = 6_000;

/// Maximum length of a generated filesystem slug component.
const MAX_SLUG_LEN: usize = 64;

/// Minimum number of prompts required in each eval bucket (`positive` and `near_miss`).
pub const MIN_EVAL_PROMPTS_PER_BUCKET: usize = 3;

/// Optional runtime or tooling requirements referenced by a chapter.
///
/// Defaults to empty lists so older stored Phase 3 chapter JSON without a
/// `requirements` field continues to deserialize cleanly.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChapterRequirements {
    #[serde(default)]
    pub sdks: Vec<String>,
    #[serde(default)]
    pub engine_versions: Vec<String>,
    #[serde(default)]
    pub databases: Vec<String>,
}

/// Strictly validated synthesis output produced for one book chapter.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChapterSynthesis {
    pub domain_tag: String,
    pub summary: String,
    pub frameworks: Vec<FrameworkItem>,
    pub decision_rules: Vec<String>,
    pub anti_patterns: Vec<String>,
    pub use_when: Vec<String>,
    pub not_for: Vec<String>,
    pub scripts: Vec<ScriptItem>,
    pub glossary: Vec<GlossaryItem>,
    #[serde(default)]
    pub requirements: ChapterRequirements,
}

/// Strictly validated day-one trigger evaluation prompts for one assembled skill.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SkillEvals {
    pub skill: String,
    pub positive: Vec<EvalPromptItem>,
    pub near_miss: Vec<EvalPromptItem>,
}

/// One trigger prompt and plain-English rationale inside `evals/evals.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EvalPromptItem {
    pub prompt: String,
    pub why: String,
}

/// One named framework, mental model, or architectural pattern from the chapter.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FrameworkItem {
    pub name: String,
    pub description: String,
}

/// Metadata linking one extracted chapter code block to a reusable script candidate.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScriptItem {
    pub code_block_index: usize,
    pub language: String,
    pub suggested_filename: String,
    pub purpose: String,
}

/// One domain term and its concise definition from the chapter.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GlossaryItem {
    pub term: String,
    pub definition: String,
}

/// One message in an OpenAI-compatible `/v1/chat/completions` request.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

impl ChatMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: "system".to_string(),
            content: content.into(),
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".to_string(),
            content: content.into(),
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: "assistant".to_string(),
            content: content.into(),
        }
    }
}

/// Details recorded when a chapter's plain text exceeded `--max-chapter-chars`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TruncationInfo {
    pub original_chars: usize,
    pub kept_chars: usize,
}

/// Failure category when parsing or validating a model's synthesis output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseValidationError {
    /// Content did not contain a syntactically valid JSON object.
    InvalidJson(String),
    /// JSON object parsed syntactically but violated the required schema or constraints.
    SchemaMismatch(String),
}

impl ParseValidationError {
    /// Short, plain-English single-line reason suitable for `[HEARTBEAT]` logs.
    pub fn plain_reason(&self) -> String {
        match self {
            ParseValidationError::InvalidJson(detail) => format!(
                "the model's answer was not valid JSON: {}",
                shorten_single_line(detail, 180)
            ),
            ParseValidationError::SchemaMismatch(detail) => format!(
                "the model's answer did not match the required JSON schema: {}",
                shorten_single_line(detail, 180)
            ),
        }
    }

    /// Detailed validation message quoted back to the model in a retry correction prompt.
    pub fn detailed_error(&self) -> &str {
        match self {
            ParseValidationError::InvalidJson(detail)
            | ParseValidationError::SchemaMismatch(detail) => detail,
        }
    }
}

/// JSON Schema describing [`ChapterSynthesis`] for `response_format: "json_schema"`.
pub fn chapter_synthesis_json_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": true,
        "required": [
            "domain_tag",
            "summary",
            "frameworks",
            "decision_rules",
            "anti_patterns",
            "use_when",
            "not_for",
            "scripts",
            "glossary"
        ],
        "properties": {
            "domain_tag": { "type": "string", "minLength": 1 },
            "summary": { "type": "string", "minLength": 1 },
            "frameworks": {
                "type": "array",
                "items": {
                    "type": "object",
                    "required": ["name", "description"],
                    "properties": {
                        "name": { "type": "string" },
                        "description": { "type": "string" }
                    }
                }
            },
            "decision_rules": {
                "type": "array",
                "items": { "type": "string" }
            },
            "anti_patterns": {
                "type": "array",
                "items": { "type": "string" }
            },
            "use_when": {
                "type": "array",
                "minItems": 1,
                "items": { "type": "string", "minLength": 1 }
            },
            "not_for": {
                "type": "array",
                "minItems": 1,
                "items": { "type": "string", "minLength": 1 }
            },
            "scripts": {
                "type": "array",
                "items": {
                    "type": "object",
                    "required": ["code_block_index", "language", "suggested_filename", "purpose"],
                    "properties": {
                        "code_block_index": { "type": "integer", "minimum": 0 },
                        "language": { "type": "string" },
                        "suggested_filename": { "type": "string" },
                        "purpose": { "type": "string" }
                    }
                }
            },
            "glossary": {
                "type": "array",
                "items": {
                    "type": "object",
                    "required": ["term", "definition"],
                    "properties": {
                        "term": { "type": "string" },
                        "definition": { "type": "string" }
                    }
                }
            },
            "requirements": {
                "type": "object",
                "properties": {
                    "sdks": { "type": "array", "items": { "type": "string" } },
                    "engine_versions": { "type": "array", "items": { "type": "string" } },
                    "databases": { "type": "array", "items": { "type": "string" } }
                }
            }
        }
    })
}

/// JSON Schema describing [`SkillEvals`] for `response_format: "json_schema"`.
pub fn skill_evals_json_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["skill", "positive", "near_miss"],
        "properties": {
            "skill": { "type": "string", "minLength": 1 },
            "positive": {
                "type": "array",
                "minItems": MIN_EVAL_PROMPTS_PER_BUCKET,
                "items": {
                    "type": "object",
                    "required": ["prompt", "why"],
                    "properties": {
                        "prompt": { "type": "string", "minLength": 1 },
                        "why": { "type": "string", "minLength": 1 }
                    }
                }
            },
            "near_miss": {
                "type": "array",
                "minItems": MIN_EVAL_PROMPTS_PER_BUCKET,
                "items": {
                    "type": "object",
                    "required": ["prompt", "why"],
                    "properties": {
                        "prompt": { "type": "string", "minLength": 1 },
                        "why": { "type": "string", "minLength": 1 }
                    }
                }
            }
        }
    })
}

/// Build the subject-agnostic system prompt specifying the chapter synthesis task and JSON schema.
pub fn build_system_prompt() -> String {
    let prompt = "\
You are a technical knowledge extractor turning one chapter of a technical book into structured JSON for a focused agent skill.
Work strictly from the chapter provided in the user message. Do not invent facts or reference other chapters.
Return ONLY a single valid JSON object (no surrounding prose) matching this exact schema:
{
  \"domain_tag\": \"short-lowercase-topic-tag\",
  \"summary\": \"concise plain-English summary of what this chapter teaches and why it matters\",
  \"frameworks\": [
    { \"name\": \"framework or pattern name\", \"description\": \"how it works and when it applies\" }
  ],
  \"decision_rules\": [\"concrete if/then engineering decision rule from this chapter\"],
  \"anti_patterns\": [\"specific mistake or pitfall warned against in this chapter\"],
  \"use_when\": [\"at least one clear scenario where an agent should apply this chapter's guidance\"],
  \"not_for\": [\"at least one clear boundary or scenario where this chapter's guidance does not apply\"],
  \"scripts\": [
    {
      \"code_block_index\": 0,
      \"language\": \"detected language string\",
      \"suggested_filename\": \"short_descriptive_filename.ext\",
      \"purpose\": \"what the code block demonstrates or automates\"
    }
  ],
  \"glossary\": [
    { \"term\": \"technical term\", \"definition\": \"clear definition grounded in this chapter\" }
  ],
  \"requirements\": {
    \"sdks\": [\"optional SDK or library names referenced by this chapter\"],
    \"engine_versions\": [\"optional tool, runtime, or engine versions referenced by this chapter\"],
    \"databases\": [\"optional database engines referenced by this chapter\"]
  }
}
Requirements:
- Every top-level key listed above must be present with the exact type shown (requirements is optional and may contain empty arrays).
- domain_tag and summary must be non-empty strings.
- use_when must contain at least 1 non-empty string.
- not_for must contain at least 1 non-empty string.
- scripts[].code_block_index must be a non-negative integer matching the 0-based index of a provided code block (or use [] when the chapter has no code blocks).
- Output raw JSON only.";
    prompt.to_string()
}

/// Build the subject-agnostic system prompt for generating day-one trigger evals (`evals/evals.json`).
pub fn build_evals_system_prompt() -> String {
    let prompt = "\
You are generating day-one trigger evals (evals/evals.json) for one focused agent skill.
Work strictly from the skill summary, Use When cues, and NOT For boundaries provided in the user message.
Return ONLY a single valid JSON object (no surrounding prose) matching this exact schema:
{
  \"skill\": \"exact-skill-slug\",
  \"positive\": [
    { \"prompt\": \"realistic user prompt that SHOULD trigger this skill\", \"why\": \"short reason why this skill fits\" }
  ],
  \"near_miss\": [
    { \"prompt\": \"realistic nearby user prompt that should NOT trigger this skill\", \"why\": \"short reason why this skill does not fit\" }
  ]
}
Requirements:
- skill must exactly match the provided Skill slug.
- positive must contain at least 3 items, each with non-empty prompt and why strings.
- near_miss must contain at least 3 items, each with non-empty prompt and why strings.
- Near-miss prompts should be plausible adjacent requests that fall outside the skill's boundaries.
- Do not include machine file paths, credentials, or external URLs.
- Output raw JSON only.";
    prompt.to_string()
}

/// Build the bounded user prompt requesting day-one trigger evals for one assembled skill.
#[allow(clippy::too_many_arguments)]
pub fn build_evals_user_prompt(
    skill_slug: &str,
    book_title: &str,
    description: &str,
    chapter_titles: &[String],
    use_when: &[String],
    not_for: &[String],
    framework_names: &[String],
) -> String {
    let mut prompt = String::new();
    prompt.push_str(&format!("Skill slug: {}\n", skill_slug));
    prompt.push_str(&format!("Book title: {}\n", book_title));
    prompt.push_str(&format!("Description: {}\n\n", description));

    if !chapter_titles.is_empty() {
        prompt.push_str("Covered chapters:\n");
        for title in chapter_titles.iter().take(12) {
            prompt.push_str(&format!("- {}\n", title));
        }
        prompt.push('\n');
    }

    prompt.push_str("Use When:\n");
    for cue in use_when.iter().take(12) {
        prompt.push_str(&format!("- {}\n", cue));
    }
    prompt.push('\n');

    prompt.push_str("NOT For:\n");
    for cue in not_for.iter().take(12) {
        prompt.push_str(&format!("- {}\n", cue));
    }

    if !framework_names.is_empty() {
        prompt.push_str("\nKey frameworks and patterns:\n");
        for name in framework_names.iter().take(12) {
            prompt.push_str(&format!("- {}\n", name));
        }
    }

    prompt.push_str(
        "\nGenerate at least 3 positive trigger prompts and at least 3 near_miss negative trigger prompts as raw JSON.",
    );
    prompt
}

/// Build the targeted retry message for failed day-one evals validation.
pub fn build_evals_correction_prompt(skill_slug: &str, validation_error: &str) -> String {
    format!(
        "Your previous evals response could not be accepted because of this validation error:\n\
         {}\n\n\
         Fix the error and return ONLY a single valid JSON object with keys: \
         skill (must be \"{}\"), positive (at least {} items with non-empty prompt and why), \
         and near_miss (at least {} items with non-empty prompt and why).",
        validation_error,
        skill_slug,
        MIN_EVAL_PROMPTS_PER_BUCKET,
        MIN_EVAL_PROMPTS_PER_BUCKET
    )
}

/// Build retry conversation messages for a failed day-one evals call.
pub fn build_evals_retry_messages(
    system_msg: &ChatMessage,
    user_msg: &ChatMessage,
    previous_raw_reply: &str,
    skill_slug: &str,
    validation_error: &str,
) -> Vec<ChatMessage> {
    let clipped_reply: String = previous_raw_reply
        .chars()
        .take(MAX_RETRY_ASSISTANT_ECHO_CHARS)
        .collect();
    vec![
        system_msg.clone(),
        user_msg.clone(),
        ChatMessage::assistant(clipped_reply),
        ChatMessage::user(build_evals_correction_prompt(skill_slug, validation_error)),
    ]
}

/// Build the bounded user prompt for a single chapter, capping text at `max_chapter_chars`.
pub fn build_chapter_user_prompt(
    book_title: &str,
    chapter: &Chapter,
    chapter_ordinal: usize,
    total_chapters: usize,
    max_chapter_chars: usize,
) -> (String, Option<TruncationInfo>) {
    let original_chars = chapter.plain_text.chars().count();
    let (chapter_text, truncation) = if original_chars > max_chapter_chars {
        let kept: String = chapter.plain_text.chars().take(max_chapter_chars).collect();
        (
            kept,
            Some(TruncationInfo {
                original_chars,
                kept_chars: max_chapter_chars,
            }),
        )
    } else {
        (chapter.plain_text.clone(), None)
    };

    let mut prompt = String::new();
    prompt.push_str(&format!("Book title: {}\n", book_title));
    prompt.push_str(&format!(
        "Chapter {}/{}: {}\n\n",
        chapter_ordinal, total_chapters, chapter.title
    ));

    if !chapter.headings.is_empty() {
        prompt.push_str("Chapter headings:\n");
        for heading in &chapter.headings {
            prompt.push_str(&format!("- [h{}] {}\n", heading.level, heading.text));
        }
        prompt.push('\n');
    }

    prompt.push_str("Chapter text:\n");
    prompt.push_str(&chapter_text);
    if truncation.is_some() {
        prompt.push_str("\n[Note: chapter text truncated at configured character limit.]");
    }
    prompt.push_str("\n\n");

    if chapter.code_blocks.is_empty() {
        prompt.push_str("Code blocks: none (set \"scripts\" to []).\n");
    } else {
        prompt.push_str(&format!(
            "Code blocks ({} total; reference by 0-based code_block_index):\n",
            chapter.code_blocks.len()
        ));
        for (idx, block) in chapter.code_blocks.iter().enumerate() {
            prompt.push_str(&format!(
                "\n[code_block_index: {}, language: {}]\n```{}\n{}\n```\n",
                idx, block.language, block.language, block.code
            ));
        }
    }

    (prompt, truncation)
}

/// Build the targeted retry message quoting the exact parse or schema validation error.
pub fn build_correction_prompt(validation_error: &str) -> String {
    format!(
        "Your previous response could not be accepted because of this validation error:\n\
         {}\n\n\
         Fix the error and return ONLY a single valid JSON object containing all required fields \
         (domain_tag, summary, frameworks, decision_rules, anti_patterns, use_when with at least 1 item, \
         not_for with at least 1 item, scripts, glossary).",
        validation_error
    )
}

/// Build retry conversation messages containing the original prompt, clipped bad output, and correction prompt.
pub fn build_retry_messages(
    system_msg: &ChatMessage,
    user_msg: &ChatMessage,
    previous_raw_reply: &str,
    validation_error: &str,
) -> Vec<ChatMessage> {
    let clipped_reply: String = previous_raw_reply
        .chars()
        .take(MAX_RETRY_ASSISTANT_ECHO_CHARS)
        .collect();
    vec![
        system_msg.clone(),
        user_msg.clone(),
        ChatMessage::assistant(clipped_reply),
        ChatMessage::user(build_correction_prompt(validation_error)),
    ]
}

/// Build the JSON POST body for an OpenAI-compatible `/v1/chat/completions` endpoint
/// using the chapter synthesis JSON schema when `response_format` is `json_schema`.
///
/// Omits `max_tokens`, `temperature`, and `response_format` whenever they are `None`.
pub fn build_chat_request_body(endpoint: &RouteEndpoint, messages: &[ChatMessage]) -> Value {
    build_chat_request_body_with_schema(
        endpoint,
        messages,
        "chapter_synthesis",
        chapter_synthesis_json_schema(),
    )
}

/// Build the JSON POST body for an OpenAI-compatible `/v1/chat/completions` endpoint
/// with an explicit schema name and JSON schema for `response_format: "json_schema"`.
///
/// Omits `max_tokens`, `temperature`, and `response_format` whenever they are `None`.
pub fn build_chat_request_body_with_schema(
    endpoint: &RouteEndpoint,
    messages: &[ChatMessage],
    schema_name: &str,
    schema: Value,
) -> Value {
    let mut map = Map::new();
    map.insert("model".to_string(), Value::String(endpoint.model.clone()));
    map.insert(
        "messages".to_string(),
        serde_json::to_value(messages).unwrap_or_else(|_| Value::Array(Vec::new())),
    );

    if let Some(max_tokens) = endpoint.max_tokens {
        map.insert("max_tokens".to_string(), json!(max_tokens));
    }

    if let Some(temperature) = endpoint.temperature {
        map.insert("temperature".to_string(), json!(temperature));
    }

    if let Some(mode) = endpoint.response_format {
        let rf_value = match mode {
            ResponseFormatMode::JsonObject => json!({ "type": "json_object" }),
            ResponseFormatMode::JsonSchema => json!({
                "type": "json_schema",
                "json_schema": {
                    "name": schema_name,
                    "strict": true,
                    "schema": schema
                }
            }),
        };
        map.insert("response_format".to_string(), rf_value);
    }

    Value::Object(map)
}

/// Extract `choices[0].message.content` from an OpenAI-compatible HTTP response body.
pub fn extract_assistant_content(response_body: &str) -> std::result::Result<String, String> {
    let parsed: Value = serde_json::from_str(response_body)
        .map_err(|err| format!("response envelope was not valid JSON: {}", err))?;

    if let Some(content) = parsed
        .get("choices")
        .and_then(|c| c.as_array())
        .and_then(|arr| arr.first())
        .and_then(|choice| choice.get("message"))
        .and_then(|msg| msg.get("content"))
        .and_then(|content| content.as_str())
    {
        return Ok(content.to_string());
    }

    if let Some(err_msg) = parsed
        .get("error")
        .and_then(|e| e.get("message"))
        .and_then(|m| m.as_str())
    {
        return Err(format!("endpoint reported error: {}", err_msg));
    }

    Err("response JSON did not contain choices[0].message.content as a string".to_string())
}

/// Parse and strictly validate day-one trigger evals JSON from model message content.
///
/// Uses the same fallback JSON extraction as chapter synthesis (bare JSON,
/// fenced ```` ```json ```` block, or first balanced `{...}` object) and enforces
/// at least [`MIN_EVAL_PROMPTS_PER_BUCKET`] positive and near-miss prompts.
pub fn parse_and_validate_skill_evals(
    raw_content: &str,
    expected_skill_slug: &str,
) -> std::result::Result<SkillEvals, ParseValidationError> {
    let json_text =
        extract_json_object(raw_content).map_err(ParseValidationError::InvalidJson)?;

    let mut evals: SkillEvals = serde_json::from_str(&json_text)
        .map_err(|err| ParseValidationError::SchemaMismatch(err.to_string()))?;

    validate_skill_evals_semantics(&mut evals, expected_skill_slug)
        .map_err(ParseValidationError::SchemaMismatch)?;

    Ok(evals)
}

fn validate_skill_evals_semantics(
    evals: &mut SkillEvals,
    expected_skill_slug: &str,
) -> std::result::Result<(), String> {
    let raw_skill = evals.skill.trim();
    if raw_skill.is_empty() {
        return Err("field 'skill' must be a non-empty string".to_string());
    }
    if raw_skill != expected_skill_slug {
        if slugify(raw_skill, "") == expected_skill_slug {
            evals.skill = expected_skill_slug.to_string();
        } else {
            return Err(format!(
                "field 'skill' was '{}', expected '{}'",
                raw_skill, expected_skill_slug
            ));
        }
    }

    if evals.positive.len() < MIN_EVAL_PROMPTS_PER_BUCKET {
        return Err(format!(
            "field 'positive' must contain at least {} prompt items (found {})",
            MIN_EVAL_PROMPTS_PER_BUCKET,
            evals.positive.len()
        ));
    }
    for (idx, item) in evals.positive.iter().enumerate() {
        if item.prompt.trim().is_empty() {
            return Err(format!(
                "field 'positive[{}].prompt' must be a non-empty string",
                idx
            ));
        }
        if item.why.trim().is_empty() {
            return Err(format!(
                "field 'positive[{}].why' must be a non-empty string",
                idx
            ));
        }
    }

    if evals.near_miss.len() < MIN_EVAL_PROMPTS_PER_BUCKET {
        return Err(format!(
            "field 'near_miss' must contain at least {} prompt items (found {})",
            MIN_EVAL_PROMPTS_PER_BUCKET,
            evals.near_miss.len()
        ));
    }
    for (idx, item) in evals.near_miss.iter().enumerate() {
        if item.prompt.trim().is_empty() {
            return Err(format!(
                "field 'near_miss[{}].prompt' must be a non-empty string",
                idx
            ));
        }
        if item.why.trim().is_empty() {
            return Err(format!(
                "field 'near_miss[{}].why' must be a non-empty string",
                idx
            ));
        }
    }

    Ok(())
}

/// Parse and strictly validate a chapter synthesis JSON object from model message content.
///
/// Accepts bare JSON directly and always falls back to extracting JSON from a ```` ```json ````
/// fenced block or the first balanced `{...}` JSON object in the response.
pub fn parse_and_validate_chapter_synthesis(
    raw_content: &str,
) -> std::result::Result<ChapterSynthesis, ParseValidationError> {
    let json_text =
        extract_json_object(raw_content).map_err(ParseValidationError::InvalidJson)?;

    let synthesis: ChapterSynthesis = serde_json::from_str(&json_text)
        .map_err(|err| ParseValidationError::SchemaMismatch(err.to_string()))?;

    validate_synthesis_semantics(&synthesis).map_err(ParseValidationError::SchemaMismatch)?;

    Ok(synthesis)
}

/// Extract a syntactically valid JSON object string from bare JSON, a fenced block,
/// or the first balanced `{...}` object in `raw`.
pub fn extract_json_object(raw: &str) -> std::result::Result<String, String> {
    let trimmed = raw.trim_start_matches('\u{FEFF}').trim();
    if trimmed.is_empty() {
        return Err("model returned an empty response".to_string());
    }

    // 1. Bare JSON object (expected when response_format is enabled or model complies cleanly).
    if trimmed.starts_with('{') && trimmed.ends_with('}') {
        if let Ok(Value::Object(_)) = serde_json::from_str::<Value>(trimmed) {
            return Ok(trimmed.to_string());
        }
    }

    // 2. Fallback: fenced ```json ... ``` blocks first, then any generic ``` ... ``` block.
    let blocks = extract_fenced_blocks(trimmed);
    for (tag, body) in blocks.iter().filter(|(tag, _)| tag == "json") {
        if let Ok(obj) = try_extract_from_fragment(body) {
            let _ = tag;
            return Ok(obj);
        }
    }
    for (_, body) in blocks.iter().filter(|(tag, _)| tag != "json") {
        if let Ok(obj) = try_extract_from_fragment(body) {
            return Ok(obj);
        }
    }

    // 3. Fallback: first balanced {...} JSON object anywhere in the content.
    extract_first_balanced_object(trimmed)
}

fn try_extract_from_fragment(fragment: &str) -> std::result::Result<String, String> {
    let trimmed = fragment.trim();
    if trimmed.starts_with('{') && trimmed.ends_with('}') {
        if let Ok(Value::Object(_)) = serde_json::from_str::<Value>(trimmed) {
            return Ok(trimmed.to_string());
        }
    }
    extract_first_balanced_object(trimmed)
}

fn extract_fenced_blocks(input: &str) -> Vec<(String, String)> {
    let mut blocks = Vec::new();
    let mut in_fence = false;
    let mut current_tag = String::new();
    let mut current_body = String::new();

    for line in input.lines() {
        let trimmed = line.trim();
        if !in_fence {
            if let Some(after) = trimmed.strip_prefix("```") {
                let tag = after
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                in_fence = true;
                current_tag = tag;
                current_body.clear();
            }
        } else if trimmed.starts_with("```") && trimmed.chars().all(|c| c == '`') {
            blocks.push((current_tag.clone(), current_body.clone()));
            in_fence = false;
            current_tag.clear();
            current_body.clear();
        } else {
            if !current_body.is_empty() {
                current_body.push('\n');
            }
            current_body.push_str(line);
        }
    }

    // Handle an unclosed fenced block (for example truncated model output inside ```json).
    if in_fence && !current_body.trim().is_empty() {
        blocks.push((current_tag, current_body));
    }

    blocks
}

fn extract_first_balanced_object(input: &str) -> std::result::Result<String, String> {
    let mut in_string = false;
    let mut escape = false;
    let mut depth: usize = 0;
    let mut start_idx: Option<usize> = None;
    let mut last_parse_error: Option<String> = None;

    for (byte_idx, ch) in input.char_indices() {
        if in_string {
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }

        match ch {
            '"' if depth > 0 => {
                in_string = true;
            }
            '{' => {
                if depth == 0 {
                    start_idx = Some(byte_idx);
                }
                depth += 1;
            }
            '}' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    if let Some(start) = start_idx.take() {
                        let candidate = &input[start..=byte_idx];
                        match serde_json::from_str::<Value>(candidate) {
                            Ok(Value::Object(_)) => return Ok(candidate.to_string()),
                            Ok(_) => {
                                last_parse_error = Some(
                                    "extracted JSON value was not a JSON object".to_string(),
                                );
                            }
                            Err(err) => {
                                last_parse_error = Some(err.to_string());
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    if depth > 0 {
        if let Some(start) = start_idx {
            let truncated = &input[start..];
            if let Err(err) = serde_json::from_str::<Value>(truncated) {
                return Err(format!("truncated or unbalanced JSON object: {}", err));
            }
        }
        return Err("truncated or unbalanced JSON object (missing closing '}')".to_string());
    }

    if let Some(err) = last_parse_error {
        return Err(err);
    }

    Err("no JSON object found in model output".to_string())
}

fn validate_synthesis_semantics(synthesis: &ChapterSynthesis) -> std::result::Result<(), String> {
    if synthesis.domain_tag.trim().is_empty() {
        return Err("field 'domain_tag' must be a non-empty string".to_string());
    }
    if synthesis.summary.trim().is_empty() {
        return Err("field 'summary' must be a non-empty string".to_string());
    }
    let valid_use_when = synthesis.use_when.iter().any(|item| !item.trim().is_empty());
    if !valid_use_when {
        return Err("field 'use_when' must contain at least 1 non-empty string".to_string());
    }
    let valid_not_for = synthesis.not_for.iter().any(|item| !item.trim().is_empty());
    if !valid_not_for {
        return Err("field 'not_for' must contain at least 1 non-empty string".to_string());
    }
    Ok(())
}

/// Convert a book or chapter title into a deterministic, portable, ASCII-only filename slug.
pub fn slugify(input: &str, fallback: &str) -> String {
    let ascii = to_ascii_safe(input).to_ascii_lowercase();
    let mut slug = String::with_capacity(ascii.len().min(MAX_SLUG_LEN));
    let mut last_was_dash = true;

    for ch in ascii.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch);
            last_was_dash = false;
        } else if !last_was_dash {
            slug.push('-');
            last_was_dash = true;
        }
        if slug.len() >= MAX_SLUG_LEN {
            break;
        }
    }

    let trimmed = slug.trim_matches('-').to_string();
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed
    }
}

/// Collapse an error string into a compact, single-line ASCII snippet.
pub fn shorten_single_line(input: &str, max_chars: usize) -> String {
    let collapsed = input
        .split_whitespace()
        .collect::<Vec<&str>>()
        .join(" ");
    let ascii = to_ascii_safe(&collapsed);
    let count = ascii.chars().count();
    if count <= max_chars {
        ascii
    } else {
        let keep = max_chars.saturating_sub(3);
        let prefix: String = ascii.chars().take(keep).collect();
        format!("{}...", prefix)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn sample_valid_json() -> &'static str {
        r#"{
          "domain_tag": "signal-processing",
          "summary": "Covers fixed-capacity ring buffers for deterministic stage handoffs.",
          "frameworks": [
            { "name": "Bounded Stage Pipeline", "description": "Isolates capture, filter, and output stages." }
          ],
          "decision_rules": ["Pre-allocate ring buffers at startup to avoid heap fragmentation."],
          "anti_patterns": ["Allocating dynamic buffers inside real-time audio callbacks."],
          "use_when": ["Designing real-time streaming pipelines with strict latency budgets."],
          "not_for": ["Batch offline ETL jobs where memory allocation spikes are harmless."],
          "scripts": [
            {
              "code_block_index": 0,
              "language": "cpp",
              "suggested_filename": "ring_buffer.hpp",
              "purpose": "Single-producer single-consumer bounded ring buffer."
            }
          ],
          "glossary": [
            { "term": "Ring Buffer", "definition": "Fixed-size circular queue with separate head and tail indices." }
          ]
        }"#
    }

    #[test]
    fn parses_bare_json_and_validates_all_fields() {
        let parsed = parse_and_validate_chapter_synthesis(sample_valid_json())
            .expect("valid JSON should parse");
        assert_eq!(parsed.domain_tag, "signal-processing");
        assert_eq!(parsed.use_when.len(), 1);
        assert_eq!(parsed.not_for.len(), 1);
        assert_eq!(parsed.scripts.len(), 1);
        assert_eq!(parsed.scripts[0].code_block_index, 0);
    }

    #[test]
    fn extracts_json_from_fenced_json_block_with_prose() {
        let wrapped = format!(
            "Here is the structured output:\n\n```json\n{}\n```\n\nHope that helps!",
            sample_valid_json()
        );
        let parsed = parse_and_validate_chapter_synthesis(&wrapped)
            .expect("fenced json block should parse");
        assert_eq!(parsed.domain_tag, "signal-processing");
    }

    #[test]
    fn extracts_first_balanced_json_object_with_braces_in_strings() {
        let content = r#"Sure, note {placeholder} is ignored. Output follows:
        {
          "domain_tag": "systems",
          "summary": "Handles {braces} and \"quotes\" cleanly.",
          "frameworks": [],
          "decision_rules": [],
          "anti_patterns": [],
          "use_when": ["Working with structured parsers."],
          "not_for": ["Unstructured creative writing."],
          "scripts": [],
          "glossary": []
        }
        Trailing comment."#;
        let parsed = parse_and_validate_chapter_synthesis(content)
            .expect("balanced JSON object should parse");
        assert_eq!(parsed.domain_tag, "systems");
        assert!(parsed.summary.contains("{braces}"));
    }

    #[test]
    fn rejects_truncated_json_as_invalid_json() {
        let err = parse_and_validate_chapter_synthesis(r#"{"domain_tag": "systems", "summary": "cut"#)
            .expect_err("truncated JSON must fail");
        assert!(matches!(err, ParseValidationError::InvalidJson(_)));
        assert!(err.plain_reason().contains("not valid JSON"));
    }

    #[test]
    fn rejects_empty_use_when_and_not_for() {
        let bad = r#"{
          "domain_tag": "systems",
          "summary": "Valid summary.",
          "frameworks": [],
          "decision_rules": [],
          "anti_patterns": [],
          "use_when": [],
          "not_for": ["Something else"],
          "scripts": [],
          "glossary": []
        }"#;
        let err = parse_and_validate_chapter_synthesis(bad)
            .expect_err("empty use_when must fail schema validation");
        assert!(matches!(err, ParseValidationError::SchemaMismatch(_)));
        assert!(err.detailed_error().contains("use_when"));
    }

    #[test]
    fn chat_request_body_omits_optional_fields_when_absent() {
        let endpoint = RouteEndpoint {
            url: "http://127.0.0.1:8080/v1/chat/completions".to_string(),
            r#type: "openai".to_string(),
            timeout_ms: 600_000,
            headers: HashMap::new(),
            model: "local".to_string(),
            max_tokens: None,
            temperature: None,
            response_format: None,
        };
        let body = build_chat_request_body(&endpoint, &[ChatMessage::user("hi")]);
        let obj = body.as_object().expect("body must be JSON object");
        assert_eq!(obj.get("model"), Some(&json!("local")));
        assert!(!obj.contains_key("max_tokens"));
        assert!(!obj.contains_key("temperature"));
        assert!(!obj.contains_key("response_format"));
    }

    #[test]
    fn chat_request_body_includes_optional_fields_when_present() {
        let endpoint = RouteEndpoint {
            url: "http://127.0.0.1:8080/v1/chat/completions".to_string(),
            r#type: "openai".to_string(),
            timeout_ms: 600_000,
            headers: HashMap::new(),
            model: "custom-local".to_string(),
            max_tokens: Some(1024),
            temperature: Some(0.1),
            response_format: Some(ResponseFormatMode::JsonObject),
        };
        let body = build_chat_request_body(&endpoint, &[ChatMessage::user("hi")]);
        assert_eq!(body["model"], json!("custom-local"));
        assert_eq!(body["max_tokens"], json!(1024));
        assert_eq!(body["temperature"], json!(0.1));
        assert_eq!(body["response_format"], json!({ "type": "json_object" }));
    }

    #[test]
    fn slugify_produces_clean_portable_slugs() {
        assert_eq!(
            slugify("Chapter 2: Low-Latency Buffer Implementation", "chapter"),
            "chapter-2-low-latency-buffer-implementation"
        );
        assert_eq!(slugify("   !!!   ", "chapter"), "chapter");
    }

    #[test]
    fn old_chapter_json_without_requirements_defaults_empty() {
        let parsed = parse_and_validate_chapter_synthesis(sample_valid_json())
            .expect("legacy JSON without requirements must parse");
        assert!(parsed.requirements.sdks.is_empty());
        assert!(parsed.requirements.engine_versions.is_empty());
        assert!(parsed.requirements.databases.is_empty());
    }

    #[test]
    fn skill_evals_parser_accepts_fenced_json_and_rejects_short_buckets() {
        let valid = r#"Here are the evals:
```json
{
  "skill": "ring-buffers",
  "positive": [
    {"prompt": "Implement a lock-free ring buffer in C++", "why": "Direct match for fixed queue design"},
    {"prompt": "Prevent heap fragmentation in streaming stages", "why": "Matches startup allocation rules"},
    {"prompt": "Size a single-producer single-consumer queue", "why": "Matches SPSC handoff patterns"}
  ],
  "near_miss": [
    {"prompt": "Design a distributed Kafka consumer group", "why": "Distributed broker, not local bounded ring buffer"},
    {"prompt": "Write a batch CSV import script", "why": "Offline batch job outside latency-sensitive streaming"},
    {"prompt": "Tune PostgreSQL vacuum thresholds", "why": "Database administration, unrelated domain"}
  ]
}
```"#;
        let parsed = parse_and_validate_skill_evals(valid, "ring-buffers")
            .expect("valid evals JSON should parse");
        assert_eq!(parsed.skill, "ring-buffers");
        assert_eq!(parsed.positive.len(), 3);
        assert_eq!(parsed.near_miss.len(), 3);

        let too_few = r#"{
  "skill": "ring-buffers",
  "positive": [
    {"prompt": "Only one", "why": "Not enough"}
  ],
  "near_miss": [
    {"prompt": "Near 1", "why": "Why 1"},
    {"prompt": "Near 2", "why": "Why 2"},
    {"prompt": "Near 3", "why": "Why 3"}
  ]
}"#;
        let err = parse_and_validate_skill_evals(too_few, "ring-buffers")
            .expect_err("fewer than 3 positive prompts must fail");
        assert!(matches!(err, ParseValidationError::SchemaMismatch(_)));
        assert!(err.detailed_error().contains("positive"));
    }
}
