//! #778: a summariser that answers with NO document is asked once more.
//!
//! A reasoning model spends the summariser's whole output allowance thinking
//! and returns nothing usable. Measured 2026-10-15: 42 `MaxTokens` stops in a
//! single day, 8 of them empty. An empty document is worse than no document —
//! `enforce_summary_budget` can only re-attach the `context-manifest` fence and
//! the §0 obligation line from a document that already carries them, so a stub
//! lands fence-less and the resuming turn loses its manifest. One session
//! compacted four times in two minutes because an empty summary bought it no
//! room.
//!
//! The fallback chain never sees this failure: a provider that answers with
//! nothing is a SUCCESS to it. So the retry has to sit above the walk, in
//! `complete_compaction_request_with_retry` — which is what these tests pin.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use crate::brain::agent::service::AgentService;
use crate::brain::agent::service::request_budget::compaction_summary_retry_allowance;
use crate::brain::provider::{
    ContentBlock, ContentDelta, LLMRequest, LLMResponse, Message, Provider, ProviderStream, Role,
    StopReason, StreamEvent, StreamMessage, TokenUsage,
};

/// Long enough that no mock in this file can reach it: these tests are about
/// how many times the summariser is asked, not how long one attempt is given.
const ATTEMPT_DEADLINE: std::time::Duration = std::time::Duration::from_secs(300);

/// #1269: the DOCUMENT budget the re-ask is aimed at — deliberately smaller
/// than the reasoning-inclusive request allowance the first attempt carried,
/// so a test can tell the two apart by the `max_tokens` it sees.
const DOC_BUDGET: u32 = 3_000;

/// Answers `empties` documents with no text, then produces one. `usize::MAX`
/// models a provider that never produces a document at all.
struct EmptyFirstMock {
    name: String,
    empties: usize,
    calls: Arc<AtomicUsize>,
}

impl EmptyFirstMock {
    fn new(name: &str, empties: usize) -> Self {
        Self {
            name: name.to_string(),
            empties,
            calls: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn call_counter(&self) -> Arc<AtomicUsize> {
        self.calls.clone()
    }

    /// Counts the call and reports whether THIS one comes back empty.
    fn is_empty_call(&self) -> bool {
        self.calls.fetch_add(1, Ordering::SeqCst) < self.empties
    }
}

#[async_trait]
impl Provider for EmptyFirstMock {
    async fn complete(
        &self,
        request: LLMRequest,
    ) -> crate::brain::provider::error::Result<LLMResponse> {
        let empty = self.is_empty_call();
        Ok(LLMResponse {
            id: format!("{}-response", self.name),
            model: request.model,
            resolved_model: None,
            content: if empty {
                Vec::new()
            } else {
                vec![ContentBlock::Text {
                    text: format!("summary from {}", self.name),
                }]
            },
            // The measured shape: the allowance was spent, the document was not
            // written. An empty stop is what the retry exists for.
            stop_reason: empty.then_some(StopReason::MaxTokens),
            usage: TokenUsage::default(),
            streaming_active_secs: None,
            tool_text_leak: false,
        })
    }

    /// Compaction asks a non-CLI provider through the stream path and folds the
    /// events into one response (#1519), so the mock answers both the same way.
    /// An empty document is a stream that never emits a text delta.
    async fn stream(
        &self,
        request: LLMRequest,
    ) -> crate::brain::provider::error::Result<ProviderStream> {
        let empty = self.is_empty_call();
        let mut events = vec![Ok(StreamEvent::MessageStart {
            message: StreamMessage {
                id: format!("{}-response", self.name),
                model: request.model,
                role: Role::Assistant,
                usage: TokenUsage::default(),
            },
        })];
        if !empty {
            events.push(Ok(StreamEvent::ContentBlockDelta {
                index: 0,
                delta: ContentDelta::TextDelta {
                    text: format!("summary from {}", self.name),
                },
            }));
        }
        events.push(Ok(StreamEvent::MessageStop));
        Ok(Box::pin(futures::stream::iter(events)))
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn default_model(&self) -> &str {
        "mock-default"
    }

    fn supported_models(&self) -> Vec<String> {
        Vec::new()
    }

    fn context_window(&self, _model: &str) -> Option<u32> {
        Some(200_000)
    }

    fn calculate_cost(&self, _model: &str, _input_tokens: u32, _output_tokens: u32) -> f64 {
        0.0
    }
}

fn request(model: &str) -> LLMRequest {
    LLMRequest::new(model.to_string(), vec![Message::user("compact me")])
}

/// The production text extractor is `pub(super)` inside the service module, so
/// mirror it here rather than widening its visibility for a test.
fn text_of(response: &LLMResponse) -> String {
    response
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Empty-at-MaxTokens on the primary must walk the fallback chain (#1007).
#[tokio::test]
async fn empty_document_is_retried_on_fallback() {
    let primary_mock = EmptyFirstMock::new("cr-empty-first", usize::MAX);
    let primary_calls = primary_mock.call_counter();
    let primary: Arc<dyn Provider> = Arc::new(primary_mock);
    let fallback_mock = EmptyFirstMock::new("cr-fallback-ok", 0);
    let fallback_calls = fallback_mock.call_counter();
    let chain: Vec<Arc<dyn Provider>> = vec![Arc::new(fallback_mock)];

    let response = AgentService::complete_compaction_request_with_retry(
        &primary,
        &chain,
        request("primary-model"),
        &CancellationToken::new(),
        ATTEMPT_DEADLINE,
        DOC_BUDGET,
        None,
        None,
    )
    .await
    .expect("#1007: the fallback must surface a usable document");

    assert_eq!(
        primary_calls.load(Ordering::SeqCst),
        2,
        "#1269: the primary is asked once and re-asked once at the document budget"
    );
    assert_eq!(
        fallback_calls.load(Ordering::SeqCst),
        1,
        "fallback is tried once"
    );
    assert_eq!(
        text_of(&response),
        "summary from cr-fallback-ok",
        "the fallback's document must reach the compaction path"
    );
}

/// The retry is for EMPTY documents only. A document that arrived on the first
/// attempt must not cost a second request — a summariser that answers costs the
/// user real tokens and real seconds.
#[tokio::test]
async fn non_empty_document_is_not_retried() {
    let mock = EmptyFirstMock::new("cr-first-try", 0);
    let calls = mock.call_counter();
    let primary: Arc<dyn Provider> = Arc::new(mock);

    let response = AgentService::complete_compaction_request_with_retry(
        &primary,
        &[],
        request("primary-model"),
        &CancellationToken::new(),
        ATTEMPT_DEADLINE,
        DOC_BUDGET,
        None,
        None,
    )
    .await
    .expect("a first-attempt document must be returned as-is");

    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "a non-empty document must not trigger the retry"
    );
    assert_eq!(text_of(&response), "summary from cr-first-try");
}

/// A provider that is simply broken must not be asked forever: exactly one
/// retry, then whatever came back is surfaced. The caller still has to decide
/// what an empty document means — silence here would be worse.
#[tokio::test]
async fn persistently_empty_document_stops_after_one_retry() {
    let mock = EmptyFirstMock::new("cr-never-answers", usize::MAX);
    let calls = mock.call_counter();
    let primary: Arc<dyn Provider> = Arc::new(mock);

    let response = AgentService::complete_compaction_request_with_retry(
        &primary,
        &[],
        request("primary-model"),
        &CancellationToken::new(),
        ATTEMPT_DEADLINE,
        DOC_BUDGET,
        None,
        None,
    )
    .await
    .expect("an empty document is not an error — it is returned, not raised");

    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "#1269: no fallback chain — primary attempt plus one document-budget re-ask"
    );
    assert!(
        text_of(&response).is_empty(),
        "a persistently empty summariser surfaces the empty document it got"
    );
}

// ---------------------------------------------------------------------------
// #994: the CUT class.
//
// `finish_reason=length` WITH text present is not a document — it is a prefix
// of one. The old predicate classified it by text length alone, so a cut
// fragment came back "healthy" and was persisted as a note: it FITS the summary
// budget by construction, which is why the trimmer never inspected the class.
// Measured 2026-11-24: 9 cut attempts in one day, one of them persisted as an
// 848-byte note carrying a 21,904-character reasoning payload and zero text
// characters.
// ---------------------------------------------------------------------------

/// Builds the exact response shape the classifier reads, without a provider.
fn answer(text: &str, stop: Option<StopReason>) -> LLMResponse {
    LLMResponse {
        id: "truth-table".to_string(),
        model: "truth-table".to_string(),
        resolved_model: None,
        content: vec![ContentBlock::Text {
            text: text.to_string(),
        }],
        stop_reason: stop,
        usage: TokenUsage::default(),
        streaming_active_secs: None,
        tool_text_leak: false,
    }
}

/// The whole truth table in one place: what the retry predicate decides for
/// every answer a summariser can give, and what the exhaustion predicate says
/// about the same answer.
#[test]
fn the_retry_predicate_classifies_every_answer() {
    // (label, text, stop_reason, expected `summariser_answer_is_retryable`)
    let table: &[(&str, &str, Option<StopReason>, bool)] = &[
        // #778: nothing was written at all. The measured reasoning-model shape.
        ("empty + MaxTokens", "", Some(StopReason::MaxTokens), true),
        ("empty + no stop reason", "", None, true),
        ("whitespace only", "  \n\t ", None, true),
        // #994: text was written and the provider says the allowance ended it.
        (
            "cut with partial text",
            "## 1. Summary\nThe lane was",
            Some(StopReason::MaxTokens),
            true,
        ),
        // A finished document must never cost a second request.
        (
            "stopped document",
            "## 1. Summary\nThe lane shipped.",
            Some(StopReason::EndTurn),
            false,
        ),
        (
            "document, no stop reason",
            "## 1. Summary\nThe lane shipped.",
            None,
            false,
        ),
        (
            "document stopped on a sequence",
            "## 1. Summary\nThe lane shipped.",
            Some(StopReason::StopSequence),
            false,
        ),
    ];

    for (label, text, stop, expected) in table {
        let response = answer(text, stop.clone());
        assert_eq!(
            AgentService::summariser_answer_is_retryable(&response),
            *expected,
            "summariser_answer_is_retryable misclassified: {label}"
        );
        // The exhaustion predicate is the `cut` half alone. An empty document
        // that stays empty is absent, not truncated, and the two get different
        // markers downstream — so this must NOT follow the retry column.
        assert_eq!(
            AgentService::completion_is_cut(&response),
            matches!(stop, Some(StopReason::MaxTokens)),
            "completion_is_cut misclassified: {label}"
        );
    }
}

/// What one mock request carried, for the tests that read the retry's aim.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Ask {
    model: String,
    max_tokens: Option<u32>,
}

/// One scripted summariser answer: the text written and the stop reason the
/// provider reports for it.
struct ScriptedMock {
    name: String,
    script: Vec<(&'static str, Option<StopReason>)>,
    calls: Arc<AtomicUsize>,
    asks: Arc<std::sync::Mutex<Vec<Ask>>>,
    /// The model id the stream's `MessageStart` names as served, when the mock
    /// models a gateway that routes to a backend other than the requested id.
    served_model: Option<&'static str>,
}

impl ScriptedMock {
    fn new(name: &str, script: Vec<(&'static str, Option<StopReason>)>) -> Self {
        assert!(
            !script.is_empty(),
            "a scripted mock needs at least one answer"
        );
        Self {
            name: name.to_string(),
            script,
            calls: Arc::new(AtomicUsize::new(0)),
            asks: Arc::new(std::sync::Mutex::new(Vec::new())),
            served_model: None,
        }
    }

    fn with_served_model(mut self, served: &'static str) -> Self {
        self.served_model = Some(served);
        self
    }

    fn call_counter(&self) -> Arc<AtomicUsize> {
        self.calls.clone()
    }

    fn asks(&self) -> Arc<std::sync::Mutex<Vec<Ask>>> {
        self.asks.clone()
    }

    fn record(&self, request: &LLMRequest) {
        self.asks.lock().expect("asks lock poisoned").push(Ask {
            model: request.model.clone(),
            max_tokens: request.max_tokens,
        });
    }

    /// The answer for THIS call. The last entry repeats, so a provider that
    /// never improves is a one-entry script rather than a special case.
    fn next_answer(&self) -> (&'static str, Option<StopReason>) {
        let index = self.calls.fetch_add(1, Ordering::SeqCst);
        self.script
            .get(index)
            .or_else(|| self.script.last())
            .cloned()
            .expect("script is non-empty")
    }
}

#[async_trait]
impl Provider for ScriptedMock {
    async fn complete(
        &self,
        request: LLMRequest,
    ) -> crate::brain::provider::error::Result<LLMResponse> {
        let (text, stop_reason) = self.next_answer();
        self.record(&request);
        Ok(LLMResponse {
            id: format!("{}-response", self.name),
            model: request.model.clone(),
            resolved_model: self.served_model.map(str::to_string),
            content: vec![ContentBlock::Text {
                text: text.to_string(),
            }],
            stop_reason,
            usage: TokenUsage::default(),
            streaming_active_secs: None,
            tool_text_leak: false,
        })
    }

    /// Compaction reaches a non-CLI provider through the stream path and folds
    /// the events into one response (#1519), so the mock has to report the stop
    /// reason the way a real stream does: on `MessageDelta`, after the text.
    async fn stream(
        &self,
        request: LLMRequest,
    ) -> crate::brain::provider::error::Result<ProviderStream> {
        let (text, stop_reason) = self.next_answer();
        self.record(&request);
        let mut events = vec![Ok(StreamEvent::MessageStart {
            message: StreamMessage {
                id: format!("{}-response", self.name),
                // #1269: the stream's `MessageStart` is where the served model
                // comes from, so the mock reports it the same way a real
                // gateway does. `match` rather than `unwrap_or`: the option
                // holds a `&'static str` and `unwrap_or` would demand the
                // borrowed request model be `'static` too.
                model: match self.served_model {
                    Some(served) => served.to_string(),
                    None => request.model.clone(),
                },
                role: Role::Assistant,
                usage: TokenUsage::default(),
            },
        })];
        if !text.is_empty() {
            events.push(Ok(StreamEvent::ContentBlockDelta {
                index: 0,
                delta: ContentDelta::TextDelta {
                    text: text.to_string(),
                },
            }));
        }
        events.push(Ok(StreamEvent::MessageDelta {
            delta: crate::brain::provider::MessageDelta {
                stop_reason,
                stop_sequence: None,
            },
            usage: TokenUsage::default(),
        }));
        events.push(Ok(StreamEvent::MessageStop));
        Ok(Box::pin(futures::stream::iter(events)))
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn default_model(&self) -> &str {
        "mock-default"
    }

    fn supported_models(&self) -> Vec<String> {
        Vec::new()
    }

    fn context_window(&self, _model: &str) -> Option<u32> {
        Some(200_000)
    }

    fn calculate_cost(&self, _model: &str, _input_tokens: u32, _output_tokens: u32) -> f64 {
        0.0
    }
}

/// A cut document costs exactly one more request, and the whole document the
/// second attempt writes is what surfaces — not the fragment.
#[tokio::test]
async fn cut_document_with_partial_text_is_retried_once() {
    let primary_mock = Arc::new(ScriptedMock::new(
        "cr-cut-primary",
        vec![("## 1. Summary\nThe lane was", Some(StopReason::MaxTokens))],
    ));
    let primary_calls = primary_mock.call_counter();
    let primary: Arc<dyn Provider> = primary_mock;
    let fallback_mock = Arc::new(ScriptedMock::new(
        "cr-cut-fallback",
        vec![(
            "## 1. Summary\nThe lane shipped.",
            Some(StopReason::EndTurn),
        )],
    ));
    let fallback_calls = fallback_mock.call_counter();
    let chain: Vec<Arc<dyn Provider>> = vec![fallback_mock];

    let response = AgentService::complete_compaction_request_with_retry(
        &primary,
        &chain,
        request("primary-model"),
        &CancellationToken::new(),
        ATTEMPT_DEADLINE,
        DOC_BUDGET,
        None,
        None,
    )
    .await
    .expect("#994/#1007: a cut document walks the fallback chain");

    assert_eq!(
        primary_calls.load(Ordering::SeqCst),
        2,
        "#1269: a cut primary is re-asked once before the chain is walked"
    );
    assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        text_of(&response),
        "## 1. Summary\nThe lane shipped.",
        "the fallback must surface a whole document"
    );
    assert!(
        !AgentService::completion_is_cut(&response),
        "the second answer is a whole document, so the caller must not mark it truncated"
    );
}

/// When the retry is cut too, the caller gets the fragment WITH the verdict
/// attached: that is what turns it into an honest marker instead of a note.
#[tokio::test]
async fn cut_document_after_retry_is_classified_cut() {
    let mock = Arc::new(ScriptedMock::new(
        "cr-always-cut",
        vec![("## 1. Summary\nThe lane was", Some(StopReason::MaxTokens))],
    ));
    let calls = mock.call_counter();
    let primary: Arc<dyn Provider> = mock;

    let response = AgentService::complete_compaction_request_with_retry(
        &primary,
        &[],
        request("primary-model"),
        &CancellationToken::new(),
        ATTEMPT_DEADLINE,
        DOC_BUDGET,
        None,
        None,
    )
    .await
    .expect("a persistently cut document is not an error — it is returned");

    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "#1269: no fallback chain — the primary is asked once and re-asked once"
    );
    assert!(
        AgentService::completion_is_cut(&response),
        "an exhausted retry must still carry the provider's cut verdict, or the \
         fragment gets persisted as a summary"
    );
    assert_eq!(
        text_of(&response),
        "## 1. Summary\nThe lane was",
        "the cut fragment is handed back for the log line, not silently dropped"
    );
}

/// The other half of the contract: a healthy document is asked ONCE. Widening
/// the predicate must not turn every compaction into two summariser calls.
#[tokio::test]
async fn a_stopped_document_with_text_is_not_retried() {
    let mock = Arc::new(ScriptedMock::new(
        "cr-clean-first",
        vec![(
            "## 1. Summary\nThe lane shipped.",
            Some(StopReason::EndTurn),
        )],
    ));
    let calls = mock.call_counter();
    let primary: Arc<dyn Provider> = mock;

    let response = AgentService::complete_compaction_request_with_retry(
        &primary,
        &[],
        request("primary-model"),
        &CancellationToken::new(),
        ATTEMPT_DEADLINE,
        DOC_BUDGET,
        None,
        None,
    )
    .await
    .expect("a healthy document is returned");

    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "a whole document must never cost a second request"
    );
    assert_eq!(text_of(&response), "## 1. Summary\nThe lane shipped.");
}
// ---------------------------------------------------------------------------
// #1269: the retry re-asks the model that ANSWERED, once, at the DOCUMENT
// budget — before the fallback chain is touched. The chain used to be the
// first move, so the provider measured as able to serve this session was
// never asked again, and every fallback inherited the allowance that had just
// cut.
// ---------------------------------------------------------------------------

/// A cut primary is re-asked ONCE, at the DOCUMENT budget rather than the
/// reasoning-inclusive request allowance, with the model the stream reported
/// as SERVED — and no fallback is touched while that re-ask can answer.
#[tokio::test]
async fn cut_primary_is_reasked_once_at_the_document_budget_with_the_served_model() {
    let primary_mock = ScriptedMock::new(
        "cr-reask-primary",
        vec![
            ("## 1. Summary\nThe lane was", Some(StopReason::MaxTokens)),
            (
                "## 1. Summary\nThe lane shipped.",
                Some(StopReason::EndTurn),
            ),
        ],
    )
    .with_served_model("inferhub/ocg/deepseek-v4.1-flash");
    let primary_asks = primary_mock.asks();
    let primary: Arc<dyn Provider> = Arc::new(primary_mock);
    let fallback_mock = ScriptedMock::new(
        "cr-reask-fallback",
        vec![(
            "## 1. Summary\nThe fallback wrote.",
            Some(StopReason::EndTurn),
        )],
    );
    let fallback_calls = fallback_mock.call_counter();
    let chain: Vec<Arc<dyn Provider>> = vec![Arc::new(fallback_mock)];

    let response = AgentService::complete_compaction_request_with_retry(
        &primary,
        &chain,
        request("auto"),
        &CancellationToken::new(),
        ATTEMPT_DEADLINE,
        DOC_BUDGET,
        None,
        None,
    )
    .await
    .expect("#1269: the re-ask must surface a usable document");

    let asks = primary_asks.lock().expect("asks lock poisoned").clone();
    assert_eq!(
        asks.len(),
        2,
        "the primary that cut must be asked exactly twice: #1269 asks again before the chain"
    );
    assert_eq!(
        asks[0].model, "auto",
        "the first ask carries the requested model"
    );
    assert_eq!(
        asks[1].model, "inferhub/ocg/deepseek-v4.1-flash",
        "the re-ask must aim the off-spelling at the model the stream says SERVED (#1269)"
    );
    assert_eq!(
        asks[1].max_tokens,
        Some(compaction_summary_retry_allowance(DOC_BUDGET)),
        "the re-ask must carry the DOCUMENT budget PLUS the finishing margin, not the \
         reasoning-inclusive allowance and not the budget exactly (#1269/#1275)"
    );
    assert_eq!(
        fallback_calls.load(Ordering::SeqCst),
        0,
        "no fallback may be touched while the re-ask can still answer (#1269)"
    );
    assert_eq!(text_of(&response), "## 1. Summary\nThe lane shipped.");
}

/// A primary that is still empty after the re-ask hands the walk to the
/// fallback chain as before — the re-ask costs exactly one extra request.
#[tokio::test]
async fn a_still_empty_primary_after_the_reask_walks_the_chain() {
    let primary_mock = ScriptedMock::new("cr-reask-empty", vec![("", Some(StopReason::MaxTokens))]);
    let primary_calls = primary_mock.call_counter();
    let primary: Arc<dyn Provider> = Arc::new(primary_mock);
    let fallback_mock = ScriptedMock::new(
        "cr-reask-empty-fallback",
        vec![(
            "## 1. Summary\nFallback document.",
            Some(StopReason::EndTurn),
        )],
    );
    let fallback_calls = fallback_mock.call_counter();
    let chain: Vec<Arc<dyn Provider>> = vec![Arc::new(fallback_mock)];

    let response = AgentService::complete_compaction_request_with_retry(
        &primary,
        &chain,
        request("primary-model"),
        &CancellationToken::new(),
        ATTEMPT_DEADLINE,
        DOC_BUDGET,
        None,
        None,
    )
    .await
    .expect("the chain must still produce a document");

    assert_eq!(
        primary_calls.load(Ordering::SeqCst),
        2,
        "attempt + one re-ask"
    );
    assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);
    assert_eq!(text_of(&response), "## 1. Summary\nFallback document.");
}

/// #1269 defect 3: a billing refusal that names an affordable size is an
/// instruction. The SAME fallback is asked again at that size instead of the
/// chain abandoning a provider that just said it can answer.
#[tokio::test]
async fn a_402_naming_an_affordable_size_is_retried_at_that_size() {
    struct BillingMock {
        name: String,
        calls: Arc<AtomicUsize>,
        asks: Arc<std::sync::Mutex<Vec<Ask>>>,
    }

    #[async_trait]
    impl Provider for BillingMock {
        async fn complete(
            &self,
            request: LLMRequest,
        ) -> crate::brain::provider::error::Result<LLMResponse> {
            self.asks.lock().expect("asks lock poisoned").push(Ask {
                model: request.model.clone(),
                max_tokens: request.max_tokens,
            });
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            if call == 0 {
                return Err(crate::brain::provider::ProviderError::ApiError {
                    status: 402,
                    message: "you requested up to 5500 tokens, but can only afford 979".to_string(),
                    error_type: None,
                });
            }
            Ok(LLMResponse {
                id: format!("{}-response", self.name),
                model: request.model.clone(),
                resolved_model: None,
                content: vec![ContentBlock::Text {
                    text: "## 1. Summary\nAffordable document.".to_string(),
                }],
                stop_reason: Some(StopReason::EndTurn),
                usage: TokenUsage::default(),
                streaming_active_secs: None,
                tool_text_leak: false,
            })
        }

        async fn stream(
            &self,
            request: LLMRequest,
        ) -> crate::brain::provider::error::Result<ProviderStream> {
            let done = self.complete(request).await?;
            let events = vec![
                Ok(StreamEvent::MessageStart {
                    message: StreamMessage {
                        id: done.id.clone(),
                        model: done.model.clone(),
                        role: Role::Assistant,
                        usage: TokenUsage::default(),
                    },
                }),
                Ok(StreamEvent::ContentBlockDelta {
                    index: 0,
                    delta: ContentDelta::TextDelta {
                        text: "## 1. Summary\nAffordable document.".to_string(),
                    },
                }),
                Ok(StreamEvent::MessageDelta {
                    delta: crate::brain::provider::MessageDelta {
                        stop_reason: Some(StopReason::EndTurn),
                        stop_sequence: None,
                    },
                    usage: TokenUsage::default(),
                }),
                Ok(StreamEvent::MessageStop),
            ];
            Ok(Box::pin(futures::stream::iter(events)))
        }

        fn name(&self) -> &str {
            &self.name
        }

        fn default_model(&self) -> &str {
            "billing-mock-model"
        }

        fn supported_models(&self) -> Vec<String> {
            Vec::new()
        }

        fn context_window(&self, _model: &str) -> Option<u32> {
            Some(200_000)
        }

        fn calculate_cost(&self, _model: &str, _in: u32, _out: u32) -> f64 {
            0.0
        }
    }

    let primary_mock = ScriptedMock::new(
        "cr-billing-primary",
        vec![("", Some(StopReason::MaxTokens))],
    );
    let primary: Arc<dyn Provider> = Arc::new(primary_mock);
    let billing = Arc::new(BillingMock {
        name: "cr-billing-fallback".to_string(),
        calls: Arc::new(AtomicUsize::new(0)),
        asks: Arc::new(std::sync::Mutex::new(Vec::new())),
    });
    let asks = billing.asks.clone();
    let calls = billing.calls.clone();
    let chain: Vec<Arc<dyn Provider>> = vec![billing];

    let response = AgentService::complete_compaction_request_with_retry(
        &primary,
        &chain,
        request("primary-model"),
        &CancellationToken::new(),
        ATTEMPT_DEADLINE,
        DOC_BUDGET,
        None,
        None,
    )
    .await
    .expect("#1269: the 402's affordable size must be used, not abandoned");

    let asks = asks.lock().expect("asks lock poisoned").clone();
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "the fallback is asked once, refused with a size, then asked once at that size"
    );
    assert_eq!(
        asks[1].max_tokens,
        Some(979),
        "the second ask must carry the affordable size the 402 named (#1269)"
    );
    assert_eq!(
        asks[1].model, asks[0].model,
        "the re-ask goes to the SAME fallback with the same model (#1269)"
    );
    assert_eq!(text_of(&response), "## 1. Summary\nAffordable document.");
}

/// The affordable-size parse: only the quota/billing class steers a request,
/// and only when the body actually names a size.
#[test]
fn the_affordable_size_parse_reads_only_a_billing_refusal() {
    use crate::brain::provider::ProviderError;
    use crate::brain::provider::error::{affordable_output_tokens, parse_affordable_output_tokens};

    let named = "you requested up to 5500 tokens, but can only afford 979";
    assert_eq!(parse_affordable_output_tokens(named), Some(979));
    assert_eq!(parse_affordable_output_tokens("can afford 0 tokens"), None);
    assert_eq!(parse_affordable_output_tokens("no size here"), None);

    let billing = ProviderError::ApiError {
        status: 402,
        message: named.to_string(),
        error_type: None,
    };
    assert_eq!(
        affordable_output_tokens(&billing),
        Some(979),
        "a 402 that names a size is an instruction (#1269)"
    );

    let generic = ProviderError::ApiError {
        status: 400,
        message: "bad parameter: can afford 979".to_string(),
        error_type: Some("invalid_request_error".to_string()),
    };
    assert_eq!(
        affordable_output_tokens(&generic),
        None,
        "a payload complaint is not a budget statement, whatever digits it carries"
    );
}
