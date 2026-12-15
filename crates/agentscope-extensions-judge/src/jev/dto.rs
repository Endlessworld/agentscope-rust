//! Typed System One request/response DTOs.
//!
//! Mirrors `io.agentscope.extensions.judge.jev.{Question, Answer, SystemOneRequest,
//! SystemOneResult, Usage}`. The Java bindings use Jackson `@JsonTypeInfo(property = "type")`
//! plus a global `SNAKE_CASE` naming strategy; here the `type` tag is serde's internal tag, and
//! the only affected field pair is [`Usage`] (`input_tokens` / `output_tokens`) whose Rust names
//! already match.
//!
//! Fields the Java records allow to be `null` stay `Option`, so that the response contract
//! checks in [`crate::jev::validation`] can report the same messages instead of failing during
//! deserialization. Unknown JSON properties are ignored, matching Jackson's
//! `FAIL_ON_UNKNOWN_PROPERTIES = false`.

use std::collections::BTreeMap;

use serde::ser::SerializeStruct;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::JevError;

/// JSON object map for arbitrary rubric / instruction payloads (Java `Map<String, Object>`).
pub type JsonMap = serde_json::Map<String, Value>;

/// What `true` and `false` mean for a [`NoulQuestion`] (Java `NoulQuestion.NoulCriteria`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NoulCriteria {
    /// Description of the affirmative outcome.
    #[serde(rename = "true", skip_serializing_if = "Option::is_none")]
    pub true_value: Option<Value>,
    /// Description of the negative outcome.
    #[serde(rename = "false", skip_serializing_if = "Option::is_none")]
    pub false_value: Option<Value>,
}

impl NoulCriteria {
    /// Creates criteria with both sides described.
    pub fn new(true_value: impl Into<Value>, false_value: impl Into<Value>) -> Self {
        Self {
            true_value: Some(true_value.into()),
            false_value: Some(false_value.into()),
        }
    }
}

/// A yes/no question whose answer is the probability that the answer is yes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NoulQuestion {
    /// Free-form instructions (Java `Object`).
    ///
    /// Java annotates the record with `@JsonInclude(NON_NULL)`, so an absent `instructions` is
    /// omitted rather than serialized as `null`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<Value>,
    /// Optional descriptions of the two outcomes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub criteria: Option<NoulCriteria>,
}

impl NoulQuestion {
    /// Creates a question with optional yes/no criteria.
    pub fn new(instructions: impl Into<Value>, criteria: Option<NoulCriteria>) -> Self {
        Self {
            instructions: Some(instructions.into()),
            criteria,
        }
    }
}

/// A closed-set selection question.
///
/// The criteria map defines the legal options and their rubrics; the model answers with one
/// chosen option plus a probability for every declared option.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChoiceQuestion {
    /// Free-form instructions (Java `Object`).
    pub instructions: Option<Value>,
    /// Legal options keyed by option id (Java `Map<String, Object>`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub criteria: Option<JsonMap>,
}

impl ChoiceQuestion {
    /// Creates a choice question from option id -> rubric entries.
    pub fn new(instructions: impl Into<Value>, criteria: JsonMap) -> Self {
        Self {
            instructions: Some(instructions.into()),
            criteria: Some(criteria),
        }
    }

    /// Creates a choice question from `(id, rubric)` pairs, preserving the given order in the
    /// resulting criteria (JSON object ordering is not semantically meaningful, but tests and
    /// request bodies read better when it is deterministic).
    pub fn from_pairs<I, K>(instructions: impl Into<Value>, options: I) -> Self
    where
        I: IntoIterator<Item = (K, Value)>,
        K: Into<String>,
    {
        let mut criteria = JsonMap::new();
        for (id, rubric) in options {
            criteria.insert(id.into(), rubric);
        }
        Self::new(instructions, criteria)
    }
}

/// An ordered rubric question.
///
/// Each criteria entry describes one level; the answer carries a probability distribution over
/// those levels plus a probability-weighted score.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScoreQuestion {
    /// Free-form instructions (Java `Object`).
    pub instructions: Option<Value>,
    /// Ordered levels (Java `List<Object>`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub criteria: Option<Vec<Value>>,
}

impl ScoreQuestion {
    /// Creates a score question from ordered level descriptions.
    pub fn new(instructions: impl Into<Value>, criteria: Vec<Value>) -> Self {
        Self {
            instructions: Some(instructions.into()),
            criteria: Some(criteria),
        }
    }

    /// The number of rubric levels, or `None` when criteria are missing.
    pub fn level_count(&self) -> Option<usize> {
        self.criteria.as_ref().map(|criteria| criteria.len())
    }
}

/// Locates one target in an image attached to a System One request (Jev 1.14).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BoxQuestion {
    /// Free-form instructions (Java `Object`).
    pub instructions: Option<Value>,
}

impl BoxQuestion {
    /// Creates a box question.
    pub fn new(instructions: impl Into<Value>) -> Self {
        Self {
            instructions: Some(instructions.into()),
        }
    }
}

/// A typed question sent to a TypeSafe System One model.
///
/// Ask for a yes/no probability, a choice, a score, or a bounding box in an image.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Question {
    /// Yes/no question.
    Noul(NoulQuestion),
    /// Closed-set selection question.
    Choice(ChoiceQuestion),
    /// Ordered rubric question.
    Score(ScoreQuestion),
    /// Bounding-box question (Jev 1.14); requires at least one attached image.
    Box(BoxQuestion),
}

impl Question {
    /// The JSON `type` discriminator used on the wire.
    pub fn type_name(&self) -> &'static str {
        match self {
            Question::Noul(_) => "noul",
            Question::Choice(_) => "choice",
            Question::Score(_) => "score",
            Question::Box(_) => "box",
        }
    }
}

/// The probability that the corresponding yes/no question is true.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NoulAnswer {
    /// Probability in `[0, 1]`.
    pub noul: Option<f64>,
}

/// A selected option and its probability distribution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChoiceAnswer {
    /// The selected option id.
    pub choice: Option<String>,
    /// Probability per declared option.
    pub probabilities: Option<BTreeMap<String, f64>>,
    /// Model confidence in `[0, 1]`.
    pub confidence: Option<f64>,
}

/// A probability-weighted score and its level distribution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScoreAnswer {
    /// Probability-weighted score, within `[0, levels - 1]`.
    pub score: Option<f64>,
    /// Human readable label per level, keyed by level index.
    pub legend: Option<BTreeMap<String, String>>,
    /// Probability per level, keyed by level index.
    pub probabilities: Option<BTreeMap<String, f64>>,
    /// Model confidence in `[0, 1]`.
    pub confidence: Option<f64>,
}

/// Edges measured from the top-left corner as fractions of image height and width
/// (Java `BoxAnswer.Box`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BoxBounds {
    /// Fraction of the image height.
    pub top: Option<f64>,
    /// Fraction of the image height.
    pub bottom: Option<f64>,
    /// Fraction of the image width.
    pub left: Option<f64>,
    /// Fraction of the image width.
    pub right: Option<f64>,
}

/// A predicted bounding box and confidence (Jev 1.14).
///
/// A box alone does not establish target presence. Pair it with a [`NoulQuestion`] when the
/// target might be absent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BoxAnswer {
    /// The predicted box (Java `BoxAnswer.box`).
    #[serde(rename = "box")]
    pub box_: Option<BoxBounds>,
    /// Model confidence in `[0, 1]`.
    pub confidence: Option<f64>,
}

/// A typed answer returned for a corresponding [`Question`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Answer {
    /// Yes/no answer.
    Noul(NoulAnswer),
    /// Closed-set selection answer.
    Choice(ChoiceAnswer),
    /// Ordered rubric answer.
    Score(ScoreAnswer),
    /// Bounding-box answer.
    Box(BoxAnswer),
}

impl Answer {
    /// The JSON `type` discriminator used on the wire.
    pub fn type_name(&self) -> &'static str {
        match self {
            Answer::Noul(_) => "noul",
            Answer::Choice(_) => "choice",
            Answer::Score(_) => "score",
            Answer::Box(_) => "box",
        }
    }
}

/// Token usage reported by the System One API.
///
/// Java declares both counters as primitive `long`, so Jackson turns a *missing* field into
/// `0` instead of failing; `#[serde(default)]` reproduces that. A `null` value still fails to
/// deserialize, exactly like Jackson binding `null` to a primitive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// Input tokens billed for this call.
    #[serde(default)]
    pub input_tokens: i64,
    /// Output tokens billed for this call.
    #[serde(default)]
    pub output_tokens: i64,
}

impl Usage {
    /// Creates a usage record.
    pub fn new(input_tokens: i64, output_tokens: i64) -> Self {
        Self {
            input_tokens,
            output_tokens,
        }
    }

    /// Whether both counters are non-negative (the extra check performed by
    /// `JevClient.validateResponse`).
    pub fn is_non_negative(&self) -> bool {
        self.input_tokens >= 0 && self.output_tokens >= 0
    }
}

/// An inline PNG or JPEG image (`io.agentscope.extensions.judge.jev.ImageAsset`).
///
/// Use [`ImageAsset::from_bytes`] for raw file contents.
#[derive(Clone, PartialEq, Eq)]
pub struct ImageAsset {
    format: String,
    data_base64: String,
}

impl ImageAsset {
    /// Validates the format and the padded Base64 payload (Java `ImageAsset(format, dataBase64)`).
    ///
    /// `format` must be lowercase `png`, `jpg` or `jpeg`; `data_base64` must be standard Base64
    /// without a data URI prefix.
    pub fn new(
        format: impl Into<String>,
        data_base64: impl Into<String>,
    ) -> Result<Self, JevError> {
        let format = format.into();
        if format != "png" && format != "jpg" && format != "jpeg" {
            return Err(JevError::invalid("image format must be png, jpg or jpeg"));
        }
        let data_base64 = data_base64.into();
        if !is_padded_base64(&data_base64) {
            return Err(JevError::invalid(
                "expected padded Base64 image data without a data URI prefix",
            ));
        }
        Ok(Self {
            format,
            data_base64,
        })
    }

    /// Encodes raw file contents once for reuse across requests or retries.
    pub fn from_bytes(format: impl Into<String>, bytes: &[u8]) -> Result<Self, JevError> {
        Self::new(format, encode_base64(bytes))
    }

    /// The lowercase image format (`png`, `jpg` or `jpeg`).
    pub fn format(&self) -> &str {
        &self.format
    }

    /// The standard Base64 payload without a data URI prefix.
    pub fn data_base64(&self) -> &str {
        &self.data_base64
    }
}

impl std::fmt::Debug for ImageAsset {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ImageAsset")
            .field("format", &self.format)
            .field("data_base64", &"<redacted>")
            .finish()
    }
}

impl std::fmt::Display for ImageAsset {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "ImageAsset[format={}, dataBase64=<redacted>]",
            self.format
        )
    }
}

impl Serialize for ImageAsset {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut state = serializer.serialize_struct("ImageAsset", 3)?;
        state.serialize_field("type", "image")?;
        state.serialize_field("format", &self.format)?;
        state.serialize_field("data_base64", &self.data_base64)?;
        state.end()
    }
}

impl<'de> Deserialize<'de> for ImageAsset {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Wire {
            #[serde(default)]
            r#type: Option<String>,
            #[serde(default)]
            format: Option<String>,
            #[serde(default)]
            data_base64: Option<String>,
        }
        let wire = Wire::deserialize(deserializer)?;
        if let Some(kind) = wire.r#type.as_deref() {
            if kind != "image" {
                return Err(serde::de::Error::custom(
                    "image asset type must be \"image\"",
                ));
            }
        }
        // Missing or `null` fields surface the same constructor messages as Java.
        Self::new(
            wire.format.unwrap_or_default(),
            wire.data_base64.unwrap_or_default(),
        )
        .map_err(serde::de::Error::custom)
    }
}

/// Standard padded Base64 matching Java's `[A-Za-z0-9+/]++={0,2}` plus length % 4 == 0.
fn is_padded_base64(data: &str) -> bool {
    if data.is_empty() || data.len() % 4 != 0 {
        return false;
    }
    let bytes = data.as_bytes();
    let padding = bytes.iter().rev().take_while(|byte| **byte == b'=').count();
    if padding > 2 {
        return false;
    }
    bytes[..bytes.len() - padding]
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'+' || *byte == b'/')
}

const BASE64_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Encodes bytes as standard padded Base64 (`Base64.getEncoder().encodeToString`).
fn encode_base64(bytes: &[u8]) -> String {
    let mut encoded = String::with_capacity((bytes.len() + 2) / 3 * 4);
    for chunk in bytes.chunks(3) {
        let first = chunk[0];
        let second = chunk.get(1).copied().unwrap_or(0);
        let third = chunk.get(2).copied().unwrap_or(0);
        encoded.push(BASE64_ALPHABET[(first >> 2) as usize] as char);
        encoded.push(BASE64_ALPHABET[(((first & 0x03) << 4) | (second >> 4)) as usize] as char);
        if chunk.len() > 1 {
            encoded.push(BASE64_ALPHABET[(((second & 0x0f) << 2) | (third >> 6)) as usize] as char);
        } else {
            encoded.push('=');
        }
        if chunk.len() > 2 {
            encoded.push(BASE64_ALPHABET[(third & 0x3f) as usize] as char);
        } else {
            encoded.push('=');
        }
    }
    encoded
}

/// A System One request.
///
/// The model may be omitted; the client then applies its configured default model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SystemOneRequest {
    /// Arbitrary state handed to the model (Java `Object`).
    pub state: Option<Value>,
    /// Optional model override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Questions keyed by question id.
    pub questions: BTreeMap<String, Question>,
    /// Inline images keyed by reference (Java `@JsonInclude(NON_EMPTY)` `assets`).
    #[serde(
        default,
        deserialize_with = "deserialize_assets",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub assets: BTreeMap<String, ImageAsset>,
}

impl SystemOneRequest {
    /// Creates a request without images.
    pub fn new(
        state: Option<Value>,
        model: Option<String>,
        questions: BTreeMap<String, Question>,
    ) -> Self {
        Self::new_with_assets(state, model, questions, BTreeMap::new())
    }

    /// Creates a request with inline images keyed by reference.
    pub fn new_with_assets(
        state: Option<Value>,
        model: Option<String>,
        questions: BTreeMap<String, Question>,
        assets: BTreeMap<String, ImageAsset>,
    ) -> Self {
        Self {
            state,
            model,
            questions,
            assets,
        }
    }

    /// Starts building a request.
    pub fn builder() -> SystemOneRequestBuilder {
        SystemOneRequestBuilder::default()
    }
}

/// Accepts a missing or `null` `assets` object as empty, like Java's compact constructor.
fn deserialize_assets<'de, D>(deserializer: D) -> Result<BTreeMap<String, ImageAsset>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<BTreeMap<String, ImageAsset>>::deserialize(deserializer)?.unwrap_or_default())
}

/// Incremental builder for [`SystemOneRequest`], mirroring Java's `SystemOneRequest.Builder`.
#[derive(Debug, Default)]
pub struct SystemOneRequestBuilder {
    state: Option<Value>,
    model: Option<String>,
    questions: BTreeMap<String, Question>,
    assets: BTreeMap<String, ImageAsset>,
}

impl SystemOneRequestBuilder {
    /// Sets the request state.
    pub fn state(mut self, state: impl Into<Value>) -> Self {
        self.state = Some(state.into());
        self
    }

    /// Sets the model override.
    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    /// Replaces the whole question map.
    pub fn questions(mut self, questions: BTreeMap<String, Question>) -> Self {
        self.questions = questions;
        self
    }

    /// Adds (or replaces) one question.
    pub fn question(mut self, id: impl Into<String>, question: Question) -> Self {
        self.questions.insert(id.into(), question);
        self
    }

    /// Attaches an image and opts this request into experimental vision support.
    ///
    /// Reference the image from the state, instructions or criteria.
    pub fn asset(mut self, reference: impl Into<String>, image: ImageAsset) -> Self {
        self.assets.insert(reference.into(), image);
        self
    }

    /// Builds the request.
    pub fn build(self) -> SystemOneRequest {
        SystemOneRequest::new_with_assets(self.state, self.model, self.questions, self.assets)
    }
}

/// A System One response (validated by [`crate::jev::validation::validate_response`]).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SystemOneResult {
    /// The model that produced the answers.
    pub model: Option<String>,
    /// Answers keyed by question id.
    pub answers: Option<BTreeMap<String, Answer>>,
    /// Token usage.
    pub usage: Option<Usage>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn option_criteria(options: &[(&str, &str)]) -> JsonMap {
        let mut criteria = JsonMap::new();
        for (id, rubric) in options {
            criteria.insert((*id).to_string(), Value::String((*rubric).to_string()));
        }
        criteria
    }

    fn all_types_request() -> SystemOneRequest {
        SystemOneRequest::builder()
            .state(json!({ "message": "My payouts are failing" }))
            .model("jev-latest")
            .question(
                "urgent",
                Question::Noul(NoulQuestion::new(
                    "Does this message express urgency?",
                    Some(NoulCriteria::new("Time sensitive", "No urgency")),
                )),
            )
            .question(
                "team",
                Question::Choice(ChoiceQuestion::new(
                    "Which team should handle this?",
                    option_criteria(&[("billing", "Payments"), ("technical", "Bugs")]),
                )),
            )
            .question(
                "frustration",
                Question::Score(ScoreQuestion::new(
                    "How frustrated is the customer?",
                    vec![json!("Calm"), json!("Frustrated"), json!("Very angry")],
                )),
            )
            .build()
    }

    #[test]
    fn serializes_and_deserializes_all_question_types() {
        let request = all_types_request();
        let json = serde_json::to_value(&request).unwrap();

        assert_eq!(json["state"]["message"], json!("My payouts are failing"));
        assert_eq!(json["model"], json!("jev-latest"));
        assert_eq!(json["questions"]["urgent"]["type"], json!("noul"));
        assert_eq!(json["questions"]["team"]["type"], json!("choice"));
        assert_eq!(json["questions"]["frustration"]["type"], json!("score"));
        assert_eq!(
            json["questions"]["urgent"]["criteria"]["true"],
            json!("Time sensitive")
        );
        assert_eq!(
            json["questions"]["team"]["criteria"]["billing"],
            json!("Payments")
        );
        assert_eq!(
            json["questions"]["frustration"]["criteria"][2],
            json!("Very angry")
        );

        let copied: SystemOneRequest = serde_json::from_value(json).unwrap();
        assert_eq!(request, copied);
    }

    #[test]
    fn omits_null_noul_criteria_and_ignores_unknown_properties() {
        let question = Question::Noul(NoulQuestion::new("Is it urgent?", None));
        let json = serde_json::to_value(&question).unwrap();
        assert_eq!(
            json,
            json!({ "type": "noul", "instructions": "Is it urgent?" })
        );

        // Jackson is configured with FAIL_ON_UNKNOWN_PROPERTIES=false, so extra fields the API
        // adds later must not break parsing.
        let parsed: Question =
            serde_json::from_value(json!({ "type": "noul", "instructions": "x", "future": 1 }))
                .unwrap();
        assert_eq!(parsed.type_name(), "noul");

        let empty: NoulCriteria = serde_json::from_value(json!({})).unwrap();
        assert_eq!(empty, NoulCriteria::default());
        assert_eq!(
            serde_json::to_value(NoulCriteria::default()).unwrap(),
            json!({})
        );
    }

    #[test]
    fn deserializes_typed_answers_and_snake_case_usage() {
        let json = serde_json::json!({
            "model": "jev-1.13.0",
            "answers": {
                "urgent": { "type": "noul", "noul": 0.91 },
                "team": {
                    "type": "choice",
                    "choice": "technical",
                    "probabilities": { "billing": 0.15, "technical": 0.85 },
                    "confidence": 0.78
                },
                "frustration": {
                    "type": "score",
                    "score": 1.05,
                    "legend": { "0": "Calm", "1": "Frustrated", "2": "Very angry" },
                    "probabilities": { "0": 0.05, "1": 0.85, "2": 0.10 },
                    "confidence": 0.92
                }
            },
            "usage": { "input_tokens": 392, "output_tokens": 65 }
        });

        let result: SystemOneResult = serde_json::from_value(json).unwrap();
        assert_eq!(result.model.as_deref(), Some("jev-1.13.0"));
        let answers = result.answers.as_ref().unwrap();
        assert_eq!(
            answers["urgent"],
            Answer::Noul(NoulAnswer { noul: Some(0.91) })
        );
        match &answers["team"] {
            Answer::Choice(choice) => {
                assert_eq!(choice.choice.as_deref(), Some("technical"));
                assert_eq!(choice.probabilities.as_ref().unwrap()["technical"], 0.85);
                assert_eq!(choice.confidence, Some(0.78));
            }
            other => panic!("expected a choice answer, got {other:?}"),
        }
        match &answers["frustration"] {
            Answer::Score(score) => {
                assert_eq!(score.score, Some(1.05));
                assert_eq!(score.legend.as_ref().unwrap()["1"], "Frustrated");
            }
            other => panic!("expected a score answer, got {other:?}"),
        }
        assert_eq!(result.usage, Some(Usage::new(392, 65)));

        let serialized = serde_json::to_value(result).unwrap();
        assert_eq!(serialized["usage"]["input_tokens"], json!(392));
        assert_eq!(serialized["usage"]["output_tokens"], json!(65));
    }

    #[test]
    fn rejects_unknown_type_discriminator() {
        let error = serde_json::from_value::<Answer>(json!({ "type": "ranking" })).unwrap_err();
        assert!(error.to_string().contains("unknown variant"), "{error}");
    }

    #[test]
    fn builder_replaces_questions_and_omits_absent_model() {
        let request = SystemOneRequest::builder()
            .state("plain state")
            .question("a", Question::Noul(NoulQuestion::new("a?", None)))
            .question("b", Question::Noul(NoulQuestion::new("b?", None)))
            .build();
        assert_eq!(request.questions.len(), 2);
        let json = serde_json::to_value(&request).unwrap();
        assert!(json.get("model").is_none());
        assert_eq!(json["state"], json!("plain state"));

        let replaced = SystemOneRequest::builder()
            .questions(BTreeMap::new())
            .build();
        assert!(replaced.questions.is_empty());
    }

    #[test]
    fn omits_null_noul_instructions_like_jackson_non_null() {
        let question = Question::Noul(NoulQuestion {
            instructions: None,
            criteria: None,
        });
        assert_eq!(
            serde_json::to_value(&question).unwrap(),
            json!({ "type": "noul" }),
            "Java's @JsonInclude(NON_NULL) omits absent instructions"
        );

        // An explicit JSON `null` still maps to `None`, so responses stay parseable.
        let parsed: Question =
            serde_json::from_value(json!({ "type": "noul", "instructions": null })).unwrap();
        assert_eq!(
            parsed,
            Question::Noul(NoulQuestion {
                instructions: None,
                criteria: None
            })
        );
    }

    #[test]
    fn usage_defaults_missing_counters_to_zero_like_a_java_primitive() {
        let usage: Usage = serde_json::from_value(json!({})).unwrap();
        assert_eq!(usage, Usage::new(0, 0));
        let partial: Usage = serde_json::from_value(json!({ "output_tokens": 7 })).unwrap();
        assert_eq!(partial, Usage::new(0, 7));

        // Jackson fails to bind `null` onto a primitive long, and so does the port.
        assert!(serde_json::from_value::<Usage>(json!({ "input_tokens": null })).is_err());
    }

    #[test]
    fn image_asset_validates_format_and_padded_base64() {
        for format in ["gif", "PNG", "jpg ", ""] {
            let error = ImageAsset::new(format, "YQ==").unwrap_err();
            assert!(error.is_invalid_argument());
            assert_eq!(error.message(), "image format must be png, jpg or jpeg");
        }
        for data in [
            "",
            "YQ",
            "YQ =",
            "Y===",
            "data:image/png;base64,YQ==",
            "YQ==\n",
        ] {
            let error = ImageAsset::new("png", data).unwrap_err();
            assert!(error.is_invalid_argument());
            assert_eq!(
                error.message(),
                "expected padded Base64 image data without a data URI prefix"
            );
        }
        for (format, data) in [("png", "YQ=="), ("jpg", "/9j/"), ("jpeg", "iVBORw==")] {
            let image = ImageAsset::new(format, data).unwrap();
            assert_eq!(image.format(), format);
            assert_eq!(image.data_base64(), data);
        }
    }

    #[test]
    fn image_asset_from_bytes_encodes_standard_base64() {
        let png = ImageAsset::from_bytes("png", &[0x89, 0x50, 0x4e, 0x47]).unwrap();
        assert_eq!(png.data_base64(), "iVBORw==");
        assert_eq!(
            ImageAsset::from_bytes("jpg", b"a").unwrap().data_base64(),
            "YQ=="
        );
        assert_eq!(
            ImageAsset::from_bytes("jpg", b"hi").unwrap().data_base64(),
            "aGk="
        );
        assert_eq!(
            ImageAsset::from_bytes("jpeg", b"abc")
                .unwrap()
                .data_base64(),
            "YWJj"
        );
        assert!(ImageAsset::from_bytes("gif", b"a").is_err());
    }

    #[test]
    fn image_asset_serializes_as_a_tagged_image_and_redacts_debug() {
        let image = ImageAsset::from_bytes("png", &[0x89, 0x50, 0x4e, 0x47]).unwrap();
        assert_eq!(
            serde_json::to_value(&image).unwrap(),
            json!({
                "type": "image",
                "format": "png",
                "data_base64": "iVBORw=="
            })
        );
        let copied: ImageAsset = serde_json::from_value(json!({
            "type": "image",
            "format": "png",
            "data_base64": "iVBORw=="
        }))
        .unwrap();
        assert_eq!(copied, image);

        assert!(!format!("{image:?}").contains("iVBORw=="));
        assert!(!format!("{image}").contains("iVBORw=="));

        // Invalid payloads are rejected on deserialization too, with Java's messages.
        let error = serde_json::from_value::<ImageAsset>(json!({
            "format": "gif",
            "data_base64": "YQ=="
        }))
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("image format must be png, jpg or jpeg"),
            "{error}"
        );
    }

    #[test]
    fn image_asset_rejects_a_non_image_type_tag() {
        let error = serde_json::from_value::<ImageAsset>(json!({
            "type": "text",
            "format": "png",
            "data_base64": "iVBORw=="
        }))
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("image asset type must be \"image\""),
            "{error}"
        );

        // A missing type keeps the previous behaviour: only format and payload are checked.
        let without_type: ImageAsset = serde_json::from_value(json!({
            "format": "png",
            "data_base64": "iVBORw=="
        }))
        .unwrap();
        assert_eq!(without_type, ImageAsset::new("png", "iVBORw==").unwrap());
    }

    #[test]
    fn request_with_images_and_a_box_question_round_trips() {
        let request = SystemOneRequest::builder()
            .model("jev-1.14.0")
            .state(json!({ "screen": "screen-1" }))
            .asset(
                "screen-1",
                ImageAsset::from_bytes("png", &[0x89, 0x50, 0x4e, 0x47]).unwrap(),
            )
            .asset("icon-2", ImageAsset::new("jpeg", "/9j/").unwrap())
            .question(
                "visible",
                Question::Noul(NoulQuestion::new("Does the screen show icon-2?", None)),
            )
            .question(
                "location",
                Question::Box(BoxQuestion::new("Locate icon-2 in the screen")),
            )
            .build();
        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(json["model"], json!("jev-1.14.0"));
        assert_eq!(json["state"]["screen"], json!("screen-1"));
        assert_eq!(json["assets"]["screen-1"]["type"], json!("image"));
        assert_eq!(json["assets"]["screen-1"]["format"], json!("png"));
        assert_eq!(json["assets"]["screen-1"]["data_base64"], json!("iVBORw=="));
        assert_eq!(json["assets"]["icon-2"]["format"], json!("jpeg"));
        assert_eq!(json["assets"]["icon-2"]["data_base64"], json!("/9j/"));
        assert_eq!(json["questions"]["location"]["type"], json!("box"));
        assert_eq!(
            json["questions"]["location"]["instructions"],
            json!("Locate icon-2 in the screen")
        );

        let copied: SystemOneRequest = serde_json::from_value(json).unwrap();
        assert_eq!(request, copied);
    }

    #[test]
    fn request_without_images_keeps_the_text_only_body() {
        let request = all_types_request();
        let json = serde_json::to_value(&request).unwrap();
        assert!(!json.as_object().unwrap().contains_key("assets"));
        assert_eq!(
            json,
            json!({
                "state": { "message": "My payouts are failing" },
                "model": "jev-latest",
                "questions": {
                    "urgent": {
                        "type": "noul",
                        "instructions": "Does this message express urgency?",
                        "criteria": { "true": "Time sensitive", "false": "No urgency" }
                    },
                    "team": {
                        "type": "choice",
                        "instructions": "Which team should handle this?",
                        "criteria": { "billing": "Payments", "technical": "Bugs" }
                    },
                    "frustration": {
                        "type": "score",
                        "instructions": "How frustrated is the customer?",
                        "criteria": ["Calm", "Frustrated", "Very angry"]
                    }
                }
            })
        );

        // Absent or `null` `assets` deserializes as no images, like Java's compact constructor.
        let mut body = json;
        body.as_object_mut()
            .unwrap()
            .insert("assets".to_string(), Value::Null);
        let parsed: SystemOneRequest = serde_json::from_value(body).unwrap();
        assert!(parsed.assets.is_empty());
        assert_eq!(parsed, request);
    }

    #[test]
    fn deserializes_and_serializes_box_answers() {
        let json = json!({
            "model": "jev-1.14.0",
            "answers": {
                "visible": { "type": "noul", "noul": 0.99 },
                "location": {
                    "type": "box",
                    "confidence": 0.9,
                    "box": { "top": 0, "bottom": 0.4, "left": 0.5, "right": 1 }
                }
            },
            "usage": { "input_tokens": 120, "output_tokens": 10 }
        });
        let result: SystemOneResult = serde_json::from_value(json).unwrap();
        let answers = result.answers.as_ref().unwrap();
        assert_eq!(
            answers["visible"],
            Answer::Noul(NoulAnswer { noul: Some(0.99) })
        );
        assert_eq!(
            answers["location"],
            Answer::Box(BoxAnswer {
                box_: Some(BoxBounds {
                    top: Some(0.0),
                    bottom: Some(0.4),
                    left: Some(0.5),
                    right: Some(1.0),
                }),
                confidence: Some(0.9),
            })
        );
        assert_eq!(answers["location"].type_name(), "box");
        let serialized = serde_json::to_value(&answers["location"]).unwrap();
        assert_eq!(
            serialized,
            json!({
                "type": "box",
                "confidence": 0.9,
                "box": { "top": 0.0, "bottom": 0.4, "left": 0.5, "right": 1.0 }
            })
        );
    }
}
