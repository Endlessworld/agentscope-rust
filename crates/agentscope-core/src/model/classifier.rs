//! Provider-neutral classifier SPI, mirroring `io.agentscope.core.classifier` (Java
//! `56bce3d19` / #4971).
//!
//! A classifier evaluates named questions against one shared input (text or JSON),
//! independently of the chat-model API. Extensions translate requests and answers at the
//! provider boundary. As in Java this is interface-first: no provider adapter, model routing or
//! runtime code consumes it yet.
//!
//! # Java -> Rust mapping notes
//!
//! * `ClassifierModel` (`@FunctionalInterface`, `Mono<ClassifierResponse>`) becomes an
//!   `async fn` trait method: the returned future is lazy until polled and yields exactly one
//!   response, matching the single-value `Mono` contract. Failures are
//!   [`crate::error::Error`]s.
//! * [`ClassifierAnswer`] is an open trait (`Send + Sync + Any`) with an `as_any` downcast
//!   hook, so extensions add question/answer pairs without touching core. Because answers and
//!   questions are trait objects, [`ClassifierResponse`] cannot be `Clone`, `PartialEq` or
//!   `Debug`, and [`ClassifierRequest`] has no `PartialEq`/`Debug`; Java's record
//!   `equals`/`hashCode`/`toString` have no counterpart. [`ClassifierRequest`] is `Clone`.
//! * Java constructors throw `IllegalArgumentException`; Rust validates in `try_new` and
//!   returns [`crate::error::Error::Other`] (the core convention for invalid arguments, e.g.
//!   `sessionId must not be blank`). Java's `NullPointerException` for null required arguments
//!   is unrepresentable: fields are owned, non-null values.
//! * Maps are owned, so the Java "shallow snapshot" holds by construction. Question names,
//!   answer names, criteria and probabilities use `BTreeMap` (lexicographic order,
//!   deterministic); Java's `LinkedHashMap` insertion order is not kept. `options` and JSON
//!   state are [`JsonMap`] and keep insertion order (`serde_json` is built with
//!   `preserve_order`).
//! * Java's `Map<String, Object>` options and `Map<String, ?>` JSON state become [`JsonMap`]
//!   (JSON values only).
//! * Blank checks use `str::trim` (Unicode whitespace).

use std::any::Any;
use std::collections::BTreeMap;
use std::sync::Arc;

use crate::error::{Error, Result};
use crate::message::JsonMap;

/// Evaluates named questions against a single input, independently of the chat model API.
///
/// Extensions translate requests and answers at the provider boundary. Implementations should
/// defer provider work until the returned future is polled and report unsupported questions
/// and provider errors as [`Error`]s.
#[async_trait::async_trait]
pub trait ClassifierModel: Send + Sync {
    /// Evaluates the request and, on success, returns exactly one response.
    ///
    /// If a provider declines an individual question, return a [`RefusalAnswer`] for that
    /// name in the response. Do not return an empty result or an error for an individual
    /// refusal. Unsupported questions and failures to execute the request are returned as
    /// errors.
    async fn classify(&self, request: ClassifierRequest) -> Result<ClassifierResponse>;
}

/// A typed result for one named [`ClassifierQuestion`].
///
/// Implementors expose [`Any`] so [`ClassifierResponse::answer_as`] can downcast. Extensions
/// define additional answers without changing core.
pub trait ClassifierAnswer: Send + Sync + Any {
    /// Upcasts to [`Any`] for downcasting; see [`ClassifierResponse::answer_as`].
    fn as_any(&self) -> &dyn Any;
}

/// A question about the shared input. Extensions can define additional question and answer
/// pairs without changing core.
pub trait ClassifierQuestion: Send + Sync {
    /// The instruction to evaluate. Use the question name if this is `None` or blank.
    fn instructions(&self) -> Option<&str>;

    /// Whether this answer has the expected type and is valid for this question's criteria.
    fn accepts(&self, answer: &dyn ClassifierAnswer) -> bool;
}

/// Evidence shared by every question in the request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClassifierInput {
    /// Plain text, for example the latest user message.
    Text(String),
    /// A JSON object, for example a structured conversation history.
    ///
    /// Explicit `null` field values are preserved; insertion order is preserved
    /// (`serde_json` `preserve_order`).
    Json(JsonMap),
}

/// Named questions about shared text or JSON state and per-call provider options.
#[derive(Clone)]
pub struct ClassifierRequest {
    state: ClassifierInput,
    questions: BTreeMap<String, Arc<dyn ClassifierQuestion>>,
    options: JsonMap,
}

impl ClassifierRequest {
    /// Creates a request with named questions and per-call options.
    ///
    /// `questions` must not be empty and question names must not be blank.
    pub fn try_new(
        state: ClassifierInput,
        questions: BTreeMap<String, Arc<dyn ClassifierQuestion>>,
        options: JsonMap,
    ) -> Result<Self> {
        if questions.is_empty() {
            return Err(Error::Other("questions must not be empty".to_string()));
        }
        if questions.keys().any(|name| name.trim().is_empty()) {
            return Err(Error::Other("question names must not be blank".to_string()));
        }
        Ok(Self {
            state,
            questions,
            options,
        })
    }

    /// Creates a request without per-call options.
    pub fn try_new_without_options(
        state: ClassifierInput,
        questions: BTreeMap<String, Arc<dyn ClassifierQuestion>>,
    ) -> Result<Self> {
        Self::try_new(state, questions, JsonMap::new())
    }

    /// Returns the shared input.
    pub fn state(&self) -> &ClassifierInput {
        &self.state
    }

    /// Returns the questions keyed by name.
    pub fn questions(&self) -> &BTreeMap<String, Arc<dyn ClassifierQuestion>> {
        &self.questions
    }

    /// Returns the per-call options.
    pub fn options(&self) -> &JsonMap {
        &self.options
    }
}

/// Answers keyed by the original question names, independent of provider response order.
///
/// A response does not retain its request.
pub struct ClassifierResponse {
    answers: BTreeMap<String, Box<dyn ClassifierAnswer>>,
}

impl ClassifierResponse {
    /// Creates a response for `request`.
    ///
    /// Every question must have a compatible answer or an explicit [`RefusalAnswer`]; missing
    /// and unexpected names are rejected, and a non-refusal answer must be accepted by its
    /// question.
    pub fn try_new(
        request: &ClassifierRequest,
        answers: BTreeMap<String, Box<dyn ClassifierAnswer>>,
    ) -> Result<Self> {
        if answers.len() != request.questions.len()
            || answers
                .keys()
                .any(|name| !request.questions.contains_key(name))
        {
            return Err(Error::Other(
                "answer names must match the question names".to_string(),
            ));
        }
        for (name, question) in &request.questions {
            let Some(answer) = answers.get(name) else {
                return Err(Error::Other(
                    "answer names must match the question names".to_string(),
                ));
            };
            if !answer.as_any().is::<RefusalAnswer>() && !question.accepts(&**answer) {
                return Err(Error::Other(format!("invalid answer for question: {name}")));
            }
        }
        Ok(Self { answers })
    }

    /// Returns the answers keyed by the original question names.
    pub fn answers(&self) -> &BTreeMap<String, Box<dyn ClassifierAnswer>> {
        &self.answers
    }

    /// Retrieves a named answer, including a [`RefusalAnswer`] if the question was declined.
    ///
    /// Returns an error if the question name is unknown.
    pub fn answer(&self, name: &str) -> Result<&dyn ClassifierAnswer> {
        match self.answers.get(name) {
            Some(answer) => Ok(&**answer),
            None => Err(Error::Other(format!("unknown question: {name}"))),
        }
    }

    /// Retrieves a named answer of the expected type.
    ///
    /// Returns an error if the question name is unknown or the answer has a different type
    /// (Java's `ClassCastException`).
    pub fn answer_as<T: ClassifierAnswer>(&self, name: &str) -> Result<&T> {
        self.answer(name)?
            .as_any()
            .downcast_ref::<T>()
            .ok_or_else(|| {
                Error::Other(format!(
                    "answer for question {name} is not of the expected type"
                ))
            })
    }
}

/// Selects a single named alternative. Each criterion maps a choice to its description, which
/// may be `None` for a label without a description.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChoiceQuestion {
    instructions: Option<String>,
    criteria: BTreeMap<String, Option<String>>,
}

impl ChoiceQuestion {
    /// Creates a question, treating blank instructions like missing instructions.
    ///
    /// `criteria` must contain at least one choice and choice names must not be blank.
    pub fn try_new(
        instructions: Option<&str>,
        criteria: BTreeMap<String, Option<String>>,
    ) -> Result<Self> {
        let instructions = instructions
            .filter(|text| !text.trim().is_empty())
            .map(str::to_owned);
        if criteria.is_empty() || criteria.keys().any(|name| name.trim().is_empty()) {
            return Err(Error::Other(
                "criteria must contain non-blank choice names".to_string(),
            ));
        }
        Ok(Self {
            instructions,
            criteria,
        })
    }

    /// Returns the criteria keyed by choice name.
    pub fn criteria(&self) -> &BTreeMap<String, Option<String>> {
        &self.criteria
    }
}

impl ClassifierQuestion for ChoiceQuestion {
    fn instructions(&self) -> Option<&str> {
        self.instructions.as_deref()
    }

    fn accepts(&self, answer: &dyn ClassifierAnswer) -> bool {
        let Some(selection) = answer.as_any().downcast_ref::<ChoiceAnswer>() else {
            return false;
        };
        self.criteria.contains_key(selection.choice())
            && (selection.probabilities().is_empty()
                || self.criteria.keys().eq(selection.probabilities().keys()))
    }
}

/// A selected alternative with optional provider-reported confidence and probabilities.
///
/// Missing confidence is `None`; an empty map means no distribution was reported. Providers
/// can round differently, so adapters validate the sum without renormalizing the values.
#[derive(Debug, Clone, PartialEq)]
pub struct ChoiceAnswer {
    choice: String,
    confidence: Option<f64>,
    probabilities: BTreeMap<String, f64>,
}

impl ChoiceAnswer {
    /// Creates an answer and validates any reported confidence and probabilities.
    pub fn try_new(
        choice: impl Into<String>,
        confidence: Option<f64>,
        probabilities: BTreeMap<String, f64>,
    ) -> Result<Self> {
        let choice = choice.into();
        if choice.trim().is_empty() {
            return Err(Error::Other("choice must not be blank".to_string()));
        }
        if let Some(confidence) = confidence {
            check_probability(confidence)?;
        }
        if probabilities.keys().any(|name| name.trim().is_empty()) {
            return Err(Error::Other(
                "probability names must not be blank".to_string(),
            ));
        }
        for probability in probabilities.values() {
            check_probability(*probability)?;
        }
        if !probabilities.is_empty() && !probabilities.contains_key(&choice) {
            return Err(Error::Other(
                "probabilities must include the selected choice".to_string(),
            ));
        }
        Ok(Self {
            choice,
            confidence,
            probabilities,
        })
    }

    /// Creates an answer without reported confidence or probabilities.
    pub fn try_choice(choice: impl Into<String>) -> Result<Self> {
        Self::try_new(choice, None, BTreeMap::new())
    }

    /// Returns the selected choice name.
    pub fn choice(&self) -> &str {
        &self.choice
    }

    /// Returns the reported confidence, if any.
    pub fn confidence(&self) -> Option<f64> {
        self.confidence
    }

    /// Returns the reported probability distribution keyed by choice name.
    pub fn probabilities(&self) -> &BTreeMap<String, f64> {
        &self.probabilities
    }
}

impl ClassifierAnswer for ChoiceAnswer {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// The provider declined to answer one question; other answers remain available.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RefusalAnswer;

impl ClassifierAnswer for RefusalAnswer {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

fn check_probability(value: f64) -> Result<()> {
    if !value.is_finite() || !(0.0..=1.0).contains(&value) {
        return Err(Error::Other(
            "confidence and probabilities must be in [0, 1]".to_string(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    use super::*;

    /// An extension-defined answer, mirroring Java `ClassifierModelTest.ScoreAnswer`.
    #[derive(Debug, PartialEq)]
    struct ScoreAnswer(f64);

    impl ClassifierAnswer for ScoreAnswer {
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    /// An extension-defined question, mirroring Java `ClassifierModelTest.ScoreQuestion`.
    struct ScoreQuestion(Option<String>);

    impl ClassifierQuestion for ScoreQuestion {
        fn instructions(&self) -> Option<&str> {
            self.0.as_deref()
        }

        fn accepts(&self, answer: &dyn ClassifierAnswer) -> bool {
            answer.as_any().downcast_ref::<ScoreAnswer>().is_some()
        }
    }

    /// A synchronous classifier built from a closure (Java's `@FunctionalInterface` lambda).
    struct FnClassifier<F>(F);

    #[async_trait::async_trait]
    impl<F> ClassifierModel for FnClassifier<F>
    where
        F: Fn(&ClassifierRequest) -> Result<ClassifierResponse> + Send + Sync,
    {
        async fn classify(&self, request: ClassifierRequest) -> Result<ClassifierResponse> {
            (self.0)(&request)
        }
    }

    fn text(value: &str) -> ClassifierInput {
        ClassifierInput::Text(value.to_string())
    }

    fn questions(
        pairs: Vec<(&'static str, Arc<dyn ClassifierQuestion>)>,
    ) -> BTreeMap<String, Arc<dyn ClassifierQuestion>> {
        pairs
            .into_iter()
            .map(|(name, question)| (name.to_string(), question))
            .collect()
    }

    fn answers(
        pairs: Vec<(&'static str, Box<dyn ClassifierAnswer>)>,
    ) -> BTreeMap<String, Box<dyn ClassifierAnswer>> {
        pairs
            .into_iter()
            .map(|(name, answer)| (name.to_string(), answer))
            .collect()
    }

    fn topic_question() -> Arc<dyn ClassifierQuestion> {
        Arc::new(
            ChoiceQuestion::try_new(
                Some("Select a topic"),
                BTreeMap::from([
                    ("orders".to_string(), Some("Order status".to_string())),
                    ("other".to_string(), Some("Other".to_string())),
                ]),
            )
            .expect("valid choice question"),
        )
    }

    fn score_question() -> Arc<dyn ClassifierQuestion> {
        Arc::new(ScoreQuestion(Some("Rate the reply".to_string())))
    }

    #[tokio::test]
    async fn matches_different_answer_types_by_name_not_position() {
        let request = ClassifierRequest::try_new(
            text("Where is my order?"),
            questions(vec![
                ("topic", topic_question()),
                ("quality", score_question()),
            ]),
            JsonMap::from_iter([("locale".to_string(), json!("en"))]),
        )
        .expect("valid request");
        let topic = ChoiceAnswer::try_new(
            "orders",
            Some(0.92),
            BTreeMap::from([("orders".to_string(), 0.87), ("other".to_string(), 0.13)]),
        )
        .expect("valid answer");

        let classifier = FnClassifier(|input: &ClassifierRequest| {
            assert_eq!(input.state(), &text("Where is my order?"));
            assert_eq!(input.options().get("locale"), Some(&json!("en")));
            assert_eq!(
                input.questions()["topic"].instructions(),
                Some("Select a topic")
            );
            // Answers may arrive in any order: they are keyed by the original question name.
            ClassifierResponse::try_new(
                input,
                answers(vec![
                    ("quality", Box::new(ScoreAnswer(3.5))),
                    ("topic", Box::new(topic.clone())),
                ]),
            )
        });

        let response = classifier.classify(request).await.expect("response");
        assert_eq!(
            response
                .answer_as::<ChoiceAnswer>("topic")
                .expect("choice answer"),
            &topic
        );
        assert_eq!(
            response
                .answer_as::<ScoreAnswer>("quality")
                .expect("score answer")
                .0,
            3.5
        );
    }

    #[test]
    fn preserves_optional_descriptions_and_missing_probabilities() {
        let question = ChoiceQuestion::try_new(
            None,
            BTreeMap::from([
                ("yes".to_string(), None),
                ("no".to_string(), Some("Not requested".to_string())),
            ]),
        )
        .expect("valid question");
        let request = ClassifierRequest::try_new(
            ClassifierInput::Json(JsonMap::from_iter([(
                "messages".to_string(),
                json!(["Hello"]),
            )])),
            questions(vec![("followUp", Arc::new(question.clone()))]),
            JsonMap::new(),
        )
        .expect("valid request");
        let answer = ChoiceAnswer::try_choice("yes").expect("valid answer");
        let response = ClassifierResponse::try_new(
            &request,
            answers(vec![("followUp", Box::new(answer.clone()))]),
        )
        .expect("valid response");

        // `BTreeMap` orders choice names lexicographically (Java kept insertion order).
        assert_eq!(
            question
                .criteria()
                .iter()
                .map(|(name, description)| (name.as_str(), description.as_deref()))
                .collect::<Vec<_>>(),
            vec![("no", Some("Not requested")), ("yes", None)]
        );
        assert_eq!(answer.confidence(), None);
        assert!(answer.probabilities().is_empty());
        assert!(request.options().is_empty());
        assert_eq!(
            response
                .answer_as::<ChoiceAnswer>("followUp")
                .expect("choice answer"),
            &answer
        );
    }

    #[test]
    fn rejects_unknown_names_or_wrong_answer_types_on_lookup() {
        let request = ClassifierRequest::try_new(
            text("Hello"),
            questions(vec![("topic", topic_question())]),
            JsonMap::new(),
        )
        .expect("valid request");
        let response = ClassifierResponse::try_new(
            &request,
            answers(vec![(
                "topic",
                Box::new(ChoiceAnswer::try_choice("other").expect("valid answer")),
            )]),
        )
        .expect("valid response");

        assert!(response.answer("unknown").is_err());
        assert!(response.answer_as::<ScoreAnswer>("topic").is_err());
        assert!(response.answer_as::<ChoiceAnswer>("topic").is_ok());
    }

    #[test]
    fn keeps_json_order_and_explicit_nulls() {
        let mut fields = JsonMap::new();
        fields.insert("unset".to_string(), Value::Null);
        fields.insert("text".to_string(), json!("Hello"));
        let request = ClassifierRequest::try_new(
            ClassifierInput::Json(fields.clone()),
            questions(vec![("topic", topic_question())]),
            fields,
        )
        .expect("valid request");

        let ClassifierInput::Json(value) = request.state() else {
            panic!("expected a JSON input");
        };
        assert!(value.contains_key("unset"));
        assert_eq!(value.get("unset"), Some(&Value::Null));
        // `serde_json` is built with `preserve_order`: insertion order survives.
        assert_eq!(
            value.keys().map(String::as_str).collect::<Vec<_>>(),
            vec!["unset", "text"]
        );
        assert!(request.options().contains_key("unset"));
        assert_eq!(request.options().get("unset"), Some(&Value::Null));
    }

    #[test]
    fn rejects_missing_or_unnamed_questions_and_choices() {
        let state = text("Hello");
        assert!(
            ClassifierRequest::try_new(state.clone(), BTreeMap::new(), JsonMap::new()).is_err()
        );
        assert!(ClassifierRequest::try_new(
            state,
            questions(vec![(" ", topic_question())]),
            JsonMap::new(),
        )
        .is_err());
        assert!(ChoiceQuestion::try_new(None, BTreeMap::new()).is_err());
        assert!(ChoiceQuestion::try_new(
            None,
            BTreeMap::from([(" ".to_string(), Some("Invalid".to_string()))]),
        )
        .is_err());
        assert!(ChoiceAnswer::try_choice("").is_err());
        assert!(ChoiceAnswer::try_new(
            "orders",
            None,
            BTreeMap::from([("other".to_string(), 1.0)]),
        )
        .is_err());
    }

    #[test]
    fn rejects_non_finite_and_out_of_range_values() {
        for invalid in [-0.1, 1.1, f64::NAN, f64::INFINITY] {
            assert!(ChoiceAnswer::try_new("orders", Some(invalid), BTreeMap::new()).is_err());
            assert!(ChoiceAnswer::try_new(
                "orders",
                None,
                BTreeMap::from([("orders".to_string(), invalid)]),
            )
            .is_err());
        }
    }

    #[test]
    fn rejects_missing_extra_or_incompatible_answers() {
        let request = ClassifierRequest::try_new(
            text("Hello"),
            questions(vec![("topic", topic_question())]),
            JsonMap::new(),
        )
        .expect("valid request");
        let other = || -> Box<dyn ClassifierAnswer> {
            Box::new(ChoiceAnswer::try_choice("other").expect("valid answer"))
        };

        assert!(ClassifierResponse::try_new(&request, BTreeMap::new()).is_err());
        assert!(ClassifierResponse::try_new(
            &request,
            answers(vec![("topic", other()), ("extra", other())])
        )
        .is_err());
        assert!(ClassifierResponse::try_new(
            &request,
            answers(vec![("topic", Box::new(ScoreAnswer(1.0)))]),
        )
        .is_err());
        assert!(ClassifierResponse::try_new(
            &request,
            answers(vec![(
                "topic",
                Box::new(ChoiceAnswer::try_choice("missing").expect("valid answer")),
            )]),
        )
        .is_err());
        // Probabilities with an unknown choice do not match the question's criteria.
        assert!(ClassifierResponse::try_new(
            &request,
            answers(vec![(
                "topic",
                Box::new(
                    ChoiceAnswer::try_new(
                        "other",
                        Some(0.8),
                        BTreeMap::from([("other".to_string(), 0.8), ("unknown".to_string(), 0.2),]),
                    )
                    .expect("valid answer"),
                ),
            )]),
        )
        .is_err());
        // A probabilities key set that only partially covers the criteria is rejected too.
        assert!(ClassifierResponse::try_new(
            &request,
            answers(vec![(
                "topic",
                Box::new(
                    ChoiceAnswer::try_new(
                        "orders",
                        None,
                        BTreeMap::from([("orders".to_string(), 1.0)]),
                    )
                    .expect("valid answer"),
                ),
            )]),
        )
        .is_err());
    }

    #[tokio::test]
    async fn emits_one_response_when_an_individual_question_is_declined() {
        let request = ClassifierRequest::try_new(
            text("Hello"),
            questions(vec![
                ("topic", topic_question()),
                ("quality", score_question()),
            ]),
            JsonMap::new(),
        )
        .expect("valid request");
        let topic = ChoiceAnswer::try_choice("orders").expect("valid answer");
        let classifier = FnClassifier(|input: &ClassifierRequest| {
            ClassifierResponse::try_new(
                input,
                answers(vec![
                    ("topic", Box::new(topic.clone())),
                    ("quality", Box::new(RefusalAnswer)),
                ]),
            )
        });

        let response = classifier.classify(request).await.expect("response");
        assert_eq!(
            response
                .answer_as::<ChoiceAnswer>("topic")
                .expect("choice answer"),
            &topic
        );
        assert_eq!(
            response
                .answer_as::<RefusalAnswer>("quality")
                .expect("refusal answer"),
            &RefusalAnswer
        );
        assert!(response.answer_as::<ScoreAnswer>("quality").is_err());
        assert!(response.answer("unknown").is_err());
    }

    #[test]
    fn refusal_does_not_relax_name_checks_or_validation_of_other_answers() {
        let request = ClassifierRequest::try_new(
            text("Hello"),
            questions(vec![
                ("topic", topic_question()),
                ("other", topic_question()),
            ]),
            JsonMap::new(),
        )
        .expect("valid request");
        let refusal = || -> Box<dyn ClassifierAnswer> { Box::new(RefusalAnswer) };

        assert!(
            ClassifierResponse::try_new(&request, answers(vec![("topic", refusal())])).is_err()
        );
        assert!(ClassifierResponse::try_new(
            &request,
            answers(vec![("topic", refusal()), ("extra", refusal())]),
        )
        .is_err());
        assert!(ClassifierResponse::try_new(
            &request,
            answers(vec![
                ("topic", refusal()),
                (
                    "other",
                    Box::new(ChoiceAnswer::try_choice("invalid").expect("valid answer")),
                ),
            ]),
        )
        .is_err());

        let response = ClassifierResponse::try_new(
            &request,
            answers(vec![("topic", refusal()), ("other", refusal())]),
        )
        .expect("valid response");
        assert_eq!(
            response
                .answer_as::<RefusalAnswer>("topic")
                .expect("refusal answer"),
            &RefusalAnswer
        );
        assert_eq!(
            response
                .answer_as::<RefusalAnswer>("other")
                .expect("refusal answer"),
            &RefusalAnswer
        );
    }

    #[tokio::test]
    async fn provider_failures_and_unsupported_questions_signal_errors() {
        let request = ClassifierRequest::try_new(
            text("Hello"),
            questions(vec![("topic", topic_question())]),
            JsonMap::new(),
        )
        .expect("valid request");
        for message in ["Provider unavailable", "Unsupported question"] {
            let classifier = FnClassifier(move |_request: &ClassifierRequest| {
                Err(Error::Other(message.to_string()))
            });
            let error = classifier
                .classify(request.clone())
                .await
                .err()
                .expect("classify must fail");
            assert_eq!(error.to_string(), message);
        }
    }

    #[test]
    fn request_keeps_concrete_accessors() {
        let options = JsonMap::from_iter([("locale".to_string(), json!("en"))]);
        let request = ClassifierRequest::try_new(
            text("Hello"),
            questions(vec![("topic", topic_question())]),
            options,
        )
        .expect("valid request");

        assert_eq!(request.state(), &text("Hello"));
        assert!(request.questions().contains_key("topic"));
        assert_eq!(request.options().get("locale"), Some(&json!("en")));

        let without_options = ClassifierRequest::try_new_without_options(
            text("Hello"),
            questions(vec![("topic", topic_question())]),
        )
        .expect("valid request");
        assert!(without_options.options().is_empty());
    }

    #[test]
    fn blank_instructions_use_the_same_fallback_as_missing_instructions() {
        let instructions = |text: Option<&str>| {
            let question = ChoiceQuestion::try_new(
                text,
                BTreeMap::from([("orders".to_string(), Some("Orders".to_string()))]),
            )
            .expect("valid question");
            question.instructions().map(str::to_owned)
        };

        assert_eq!(instructions(None), None);
        assert_eq!(instructions(Some("")), None);
        assert_eq!(instructions(Some(" \t\n")), None);
        assert_eq!(
            instructions(Some(" Choose a topic ")),
            Some(" Choose a topic ".to_string())
        );
    }

    #[test]
    fn rejects_blank_probability_names() {
        assert!(
            ChoiceAnswer::try_new("orders", None, BTreeMap::from([(" ".to_string(), 0.2)]),)
                .is_err()
        );
        assert!(ChoiceAnswer::try_new(
            "orders",
            None,
            BTreeMap::from([("orders".to_string(), 0.8), (" ".to_string(), 0.2)]),
        )
        .is_err());
    }
}
