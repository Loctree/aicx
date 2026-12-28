// 𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍. with AI Agents by Vetcoders (c)2024-2026 LibraxisAI
//! Optional read-only stages on the filtered, published search result pool.

mod config;
mod decision;
mod http;
mod judge;
mod rerank;

pub use config::QualityConfig;

use std::time::Instant;

use aicx_retrieve::{RequestedMode, RetrievalEvidence, RetrievalOutcome};
use anyhow::{Result, ensure};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    evidence::{EvidenceReport, build_evidence_report},
    rank::FuzzyResult,
    search_engine::{PublishedHits, PublishedSearch, finalize_fuzzy_results},
};
use config::Setting;

const QUERY_BYTES: usize = 4096;

/// The query as it may leave the process for a model endpoint: redacted
/// first, then checked against the input budget.
fn checked_query(text: &str) -> Result<String> {
    let text = crate::redact::redact_secrets(text);
    ensure!(
        text.len() <= QUERY_BYTES,
        "query exceeds the model input budget"
    );
    Ok(text)
}

/// One candidate rendered for a model endpoint. Redacted before the budget
/// check, so the budget measures exactly the bytes that are sent.
fn document(hit: &FuzzyResult, bytes: usize) -> Result<String> {
    let filename = hit.file.rsplit(['/', '\\']).next().unwrap_or("");
    let metadata = [
        hit.project.as_str(),
        hit.kind.as_str(),
        hit.date.as_str(),
        filename,
        hit.label.as_str(),
    ];
    let lines = hit.matched_lines.iter().map(String::as_str).chain(metadata);
    let text = crate::redact::redact_secrets(
        &lines
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
    );
    // Passage selection belongs to retrieval. Silently cutting the selected
    // evidence at a byte limit changes the answer shown to the model.
    ensure!(
        text.len() <= bytes,
        "focused evidence exceeds the per-document model budget"
    );
    Ok(text)
}

/// The candidates one model stage actually sends: those whose focused
/// evidence fits the per-document budget, in pool order. Oversized
/// candidates are skipped and counted, never truncated.
struct ModelBatch {
    /// Pool index of each sent document; `documents[i]` renders `pool[indices[i]]`.
    indices: Vec<usize>,
    documents: Vec<String>,
    skipped_oversized: usize,
}

impl ModelBatch {
    fn coverage(&self) -> Coverage {
        Coverage {
            scored: self.documents.len(),
            skipped_oversized: self.skipped_oversized,
        }
    }
}

/// Partition `pool` against the per-document budget. Fails only when the
/// pool is non-empty and no candidate fits.
fn model_batch(pool: &[FuzzyResult], bytes: usize) -> Result<ModelBatch> {
    let mut batch = ModelBatch {
        indices: Vec::with_capacity(pool.len()),
        documents: Vec::with_capacity(pool.len()),
        skipped_oversized: 0,
    };
    for (index, hit) in pool.iter().enumerate() {
        match document(hit, bytes) {
            Ok(text) => {
                batch.indices.push(index);
                batch.documents.push(text);
            }
            Err(_) => batch.skipped_oversized += 1,
        }
    }
    ensure!(
        pool.is_empty() || !batch.documents.is_empty(),
        "focused evidence of all {} candidates exceeds the per-document model budget",
        pool.len()
    );
    Ok(batch)
}

/// How much of the candidate pool a model stage scored.
#[derive(Clone, Copy)]
struct Coverage {
    scored: usize,
    skipped_oversized: usize,
}

#[derive(Serialize)]
struct Stage {
    status: &'static str,
    model: Option<String>,
    elapsed_ms: u128,
    candidate_count: usize,
    /// Candidates the model actually scored.
    scored_count: usize,
    /// Candidates left out because their evidence exceeds the per-document budget.
    skipped_oversized: usize,
    /// `full` or `partial` once the stage ran; absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    coverage: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    failure_detail: Option<String>,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    assessment: Option<decision::Assessment>,
}

impl Stage {
    fn new(setting: &Setting) -> Self {
        let (status, model, detail) = match setting {
            Setting::Disabled => ("disabled", None, None),
            Setting::LocalReranker => ("skipped", None, None),
            Setting::Configured(e) => ("skipped", Some(e.model.clone()), None),
            Setting::Invalid(msg) => ("failed", None, Some(msg.clone())),
        };
        Self {
            status,
            model,
            elapsed_ms: 0,
            candidate_count: 0,
            scored_count: 0,
            skipped_oversized: 0,
            coverage: None,
            failure_detail: detail,
            assessment: None,
        }
    }

    fn record_coverage(&mut self, coverage: Coverage) {
        self.scored_count = coverage.scored;
        self.skipped_oversized = coverage.skipped_oversized;
        self.coverage = Some(if coverage.skipped_oversized > 0 {
            "partial"
        } else {
            "full"
        });
    }

    fn skip(&mut self, reason: &str) {
        if self.status == "skipped" {
            self.failure_detail = Some(reason.to_owned());
        }
    }

    fn finish<T>(&mut self, start: Instant, result: anyhow::Result<T>) -> Option<T> {
        self.elapsed_ms = start.elapsed().as_millis();
        match result {
            Ok(value) => {
                self.status = "applied";
                Some(value)
            }
            Err(err) => {
                self.status = "failed";
                self.failure_detail = Some(err.to_string());
                None
            }
        }
    }
}

async fn rank(setting: &Setting, query: &str, hits: &mut [FuzzyResult]) -> Stage {
    let mut stage = Stage::new(setting);
    if let Setting::Configured(endpoint) = setting {
        stage.candidate_count = hits.len().min(endpoint.max_candidates);
        if stage.candidate_count > 0 {
            let start = Instant::now();
            let result = rerank::reorder(endpoint, query, &mut hits[..stage.candidate_count]).await;
            // `applied` whenever at least one candidate was scored, so the
            // decision stage still runs on a partially covered pool.
            if let Some(coverage) = stage.finish(start, result) {
                stage.record_coverage(coverage);
            }
        }
    }
    stage
}

#[derive(Serialize)]
struct QualityReport {
    original_query: String,
    executed_query: String,
    attempts: u8,
    rerank: Stage,
    decision: Stage,
    // The decision cites the first pass even when the returned results came from refinement.
    served_evidence: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    initial_rerank: Option<Stage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    initial_dense_failure: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    refinement_failure: Option<String>,
}

impl QualityReport {
    fn new(config: &QualityConfig, query: &str) -> Self {
        Self {
            original_query: query.to_owned(),
            executed_query: query.to_owned(),
            attempts: 0,
            rerank: Stage::new(&config.reranker),
            decision: Stage::new(&config.decision),
            served_evidence: Vec::new(),
            initial_rerank: None,
            initial_dense_failure: None,
            refinement_failure: None,
        }
    }
}

/// Both renderers use this envelope. With no diagnostics, JSON passes through verbatim.
pub struct SearchTelemetry {
    quality: Option<QualityReport>,
    dense_failure: Option<&'static str>,
}

impl SearchTelemetry {
    pub fn new(config: &QualityConfig, query: &str) -> Self {
        Self {
            quality: config
                .has_explicit_config()
                .then(|| QualityReport::new(config, query)),
            dense_failure: None,
        }
    }

    pub fn record_base(&mut self, hits: &PublishedHits) {
        self.dense_failure = hits.dense_failure;
    }

    pub fn skip(&mut self, reason: &str) {
        if let Some(q) = self.quality.as_mut() {
            q.rerank.skip(reason);
            q.decision.skip(reason);
        }
    }

    pub async fn apply(
        &mut self,
        config: &QualityConfig,
        query: &str,
        scope: &PublishedSearch,
        base: &mut PublishedHits,
    ) {
        self.record_base(base);
        let dense = base.used_semantic();
        if !dense && !config.rerank_requested && !config.decision_requested {
            self.skip("serving published Tantivy results");
            return;
        }
        let hits = &mut base.filtered.outcome.results;
        if !config.active() || (hits.is_empty() && self.quality.is_none()) {
            return;
        }
        let q = self
            .quality
            .get_or_insert_with(|| QualityReport::new(config, query));
        let local =
            if dense && !hits.is_empty() && matches!(config.reranker, Setting::LocalReranker) {
                Some(match http::discover_local_reranker().await {
                    Ok(endpoint) => Setting::Configured(endpoint),
                    Err(error) => Setting::Invalid(error.to_string()),
                })
            } else {
                None
            };
        let reranker = if dense || config.rerank_requested {
            let reranker = local.as_ref().unwrap_or(&config.reranker);
            q.rerank = rank(reranker, query, hits).await;
            reranker
        } else {
            q.rerank.skip("serving published Tantivy results");
            &Setting::Disabled
        };
        if scope.is_explicit_decision_question(query) {
            q.decision
                .skip("decision questions use source-backed answerability");
            return;
        }
        if !config.decision_requested && q.rerank.status != "applied" {
            q.decision.skip("reranking did not complete");
            return;
        }
        let Setting::Configured(endpoint) = &config.decision else {
            return;
        };
        let candidates = &hits[..hits.len().min(endpoint.max_candidates)];
        q.decision.candidate_count = candidates.len();
        let start = Instant::now();
        let answer = match model_batch(candidates, endpoint.max_doc_bytes) {
            Ok(batch) => {
                // `doc<N>` ids name the exact subset sent to the model.
                q.served_evidence = batch
                    .indices
                    .iter()
                    .enumerate()
                    .map(|(position, &index)| {
                        let hit = &candidates[index];
                        json!({
                            "id": decision::evidence_id(position), "path": hit.path, "label": hit.label
                        })
                    })
                    .collect();
                let coverage = batch.coverage();
                decision::assess(endpoint, query, &batch)
                    .await
                    .map(|assessment| (assessment, coverage))
            }
            Err(error) => Err(error),
        };
        if let Some((assessment, coverage)) = q.decision.finish(start, answer) {
            q.decision.record_coverage(coverage);
            q.decision.assessment = Some(assessment);
        }
        if candidates.is_empty() {
            // Local evidence is conclusive only about the absence of candidates.
            q.decision.status = "skipped";
        }
        let refined = q
            .decision
            .assessment
            .as_ref()
            .and_then(|a| a.refined_query.as_deref());
        let Some(refined) = refined.filter(|_| endpoint.max_refinements > 0) else {
            return;
        };
        // Only the frozen retrieval and rerank stages run on the second pass.
        q.attempts = 1;
        let refined_query = refined.trim().to_owned();
        let request = refined_query.clone();
        let mut frozen_scope = scope.clone();
        // An unavailable embedder already failed on this request. Refine on
        // the same published lexical backend without paying its timeout twice.
        frozen_scope.embedder_cached_unavailable |=
            base.dense_failure == Some("embedder_unavailable");
        let result = tokio::task::spawn_blocking(move || frozen_scope.retrieve(&request)).await;
        let mut next = match result {
            Ok(Ok(next)) if !next.filtered.outcome.results.is_empty() => next,
            Ok(Ok(_)) => {
                q.refinement_failure = Some("refinement returned no matching candidates".into());
                return;
            }
            Ok(Err(error)) => {
                q.refinement_failure = Some(format!("refinement failed ({})", error.kind()));
                return;
            }
            Err(_) => {
                q.refinement_failure = Some("refinement worker failed".into());
                return;
            }
        };
        if dense && !next.used_semantic() {
            q.refinement_failure = Some(format!(
                "refinement served Tantivy ({})",
                next.dense_failure
                    .unwrap_or("semantic retrieval unavailable")
            ));
            return;
        }
        let next_rank = rank(reranker, &refined_query, &mut next.filtered.outcome.results).await;
        if q.rerank.status == "applied" && next_rank.status != "applied" {
            q.refinement_failure = next_rank.failure_detail;
            return;
        }
        q.initial_rerank = Some(std::mem::replace(&mut q.rerank, next_rank));
        q.initial_dense_failure = self.dense_failure;
        self.dense_failure = match (self.dense_failure, next.dense_failure) {
            (Some("embedder_unavailable"), Some("embedder_negative_cache")) => {
                Some("embedder_unavailable")
            }
            (_, current) => current,
        };
        q.executed_query = refined_query;
        next.retain_decision_generation_from(base);
        *base = next;
    }

    pub fn attach(&self, payload: String) -> serde_json::Result<String> {
        if self.quality.is_none() && self.dense_failure.is_none() {
            return Ok(payload);
        }
        let mut value: Value = serde_json::from_str(&payload)?;
        if let Some(quality) = &self.quality {
            value["retrieval_quality"] = serde_json::to_value(quality)?;
        }
        if let Some(kind) = self.dense_failure {
            value["dense_fallback"] =
                json!({"status": "failed", "failure_detail": kind, "backend": "lexical_tantivy"});
        }
        serde_json::to_string(&value)
    }

    pub fn retrieval(&self, base: RetrievalOutcome) -> RetrievalOutcome {
        let Some(kind) = self.dense_failure else {
            return base;
        };
        if base
            .fallback_reason
            .as_deref()
            .is_some_and(|reason| reason.starts_with("semantic_not_built"))
        {
            return base;
        }
        RetrievalOutcome::from_evidence(
            RequestedMode::Hybrid,
            RetrievalEvidence {
                executed_path: Some(base.executed_path),
                examined_count: Some(base.examined_count),
                matched_count: base.matched_count,
                stale_evidence: base.stale_evidence,
                fallback_reason: Some(format!("{kind}: served published Tantivy results")),
            },
        )
    }

    pub fn print_summary(&self) {
        if let Some(kind) = self.dense_failure {
            eprintln!("search: dense retrieval failed ({kind}); serving published Tantivy results");
        }
        if let Some(q) = &self.quality {
            let details: Vec<_> = [
                &q.rerank.failure_detail,
                &q.decision.failure_detail,
                &q.refinement_failure,
            ]
            .into_iter()
            .filter_map(|s| s.as_deref())
            .collect();
            let verdict = q
                .decision
                .assessment
                .as_ref()
                .map(|a| match a.verdict {
                    decision::Verdict::Sufficient => "sufficient",
                    decision::Verdict::Insufficient => "insufficient",
                    decision::Verdict::Refine => "refine",
                })
                .unwrap_or("unassessed");
            eprintln!(
                "retrieval quality: rerank={} decision={} verdict={} refinements={} {}",
                q.rerank.status,
                q.decision.status,
                verdict,
                q.attempts,
                details.join(" / ")
            );
        }
    }

    fn reranked(&self) -> bool {
        self.quality
            .as_ref()
            .is_some_and(|q| q.rerank.status == "applied")
    }

    pub fn finalize(
        &self,
        query: &str,
        mut hits: Vec<FuzzyResult>,
        kind: Option<&str>,
        sort: Option<&str>,
        limit: usize,
    ) -> Vec<FuzzyResult> {
        if self.reranked() && matches!(sort, None | Some("score")) {
            hits.retain(|hit| kind.is_none_or(|k| hit.kind == k));
            // Exact project intent outranks a cross-encoder's preference
            // for generic discussion. The stable sort preserves the
            // model's order among results from the same project. A lexical
            // project tier still leads, so rerank cannot bury it under score.
            hits.sort_by(|a, b| {
                crate::search_engine::public_project_tier(query, b)
                    .cmp(&crate::search_engine::public_project_tier(query, a))
                    .then_with(|| {
                        crate::search_engine::project_query_overlap(query, b)
                            .cmp(&crate::search_engine::project_query_overlap(query, a))
                    })
                    .then_with(|| {
                        crate::search_engine::lexical_result_evidence_class(query, b).cmp(
                            &crate::search_engine::lexical_result_evidence_class(query, a),
                        )
                    })
            });
            hits.truncate(limit);
            hits
        } else {
            finalize_fuzzy_results(query, hits, kind, sort, limit)
        }
    }

    pub fn evidence(
        &self,
        query: &str,
        mut hits: Vec<FuzzyResult>,
        limit: usize,
    ) -> EvidenceReport {
        let executed = self
            .quality
            .as_ref()
            .map_or(query, |q| q.executed_query.as_str());
        if !self.reranked() {
            return build_evidence_report(executed, hits, limit);
        }
        // Apply evidence scoring/dedup to the selected cross-encoder hits.
        // Keep evidence labels and scores, then restore the admitted order.
        hits.truncate(limit.max(1));
        let order: std::collections::HashMap<_, _> = hits
            .iter()
            .enumerate()
            .map(|(i, h)| (h.path.clone(), i))
            .collect();
        let mut report = build_evidence_report(executed, hits, limit);
        report
            .items
            .sort_by_key(|item| order.get(&item.path).copied().unwrap_or(usize::MAX));
        report
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result_with_text(text: &str) -> FuzzyResult {
        FuzzyResult {
            file: "/tmp/evidence.md".into(),
            path: "/tmp/evidence.md".into(),
            project: "loctree/aicx".into(),
            kind: "conversations".into(),
            frame_kind: Some("conversation".into()),
            agent: "codex".into(),
            date: "2026-11-25".into(),
            timestamp: None,
            score: 50,
            label: "hybrid_rrf:fixture".into(),
            density: 0.1,
            matched_lines: vec![text.into()],
            session_id: Some("fixture".into()),
            cwd: None,
            retrieved_project_tier: None,
            lexical_echo_only: false,
        }
    }

    #[test]
    fn model_document_preserves_the_complete_focused_evidence() {
        let text = "Zażółć gęślą jaźń. The complete answer survives model input.".repeat(20);
        let document = document(&result_with_text(&text), 4096).unwrap();
        assert!(document.contains(&text));
        assert!(!document.ends_with('…'));
    }

    #[test]
    fn oversized_model_document_is_rejected_instead_of_silently_truncated() {
        let error = document(&result_with_text(&"complete evidence".repeat(100)), 64).unwrap_err();
        assert!(error.to_string().contains("focused evidence"));
    }

    #[test]
    fn exact_project_intent_survives_cross_encoder_ordering() {
        let query = "loctree aicx semantyczna mapa kodu";
        let mut expected = result_with_text("The map implementation is in loctree/aicx");
        expected.project = "loctree/aicx".into();
        let mut generic = result_with_text("A generic Loctree discussion");
        generic.project = "sampleorg/depot-log".into();
        let config = QualityConfig {
            reranker: Setting::Disabled,
            decision: Setting::Disabled,
            rerank_requested: false,
            decision_requested: false,
        };
        let mut report = QualityReport::new(&config, query);
        report.rerank.status = "applied";
        let telemetry = SearchTelemetry {
            quality: Some(report),
            dense_failure: None,
        };
        let hits = telemetry.finalize(query, vec![generic, expected], None, None, 2);
        assert_eq!(hits[0].project, "loctree/aicx");
    }

    #[test]
    fn telemetry_retrieval_preserves_semantic_not_built_when_deep_dense_fails() {
        let config = QualityConfig {
            reranker: Setting::Disabled,
            decision: Setting::Disabled,
            rerank_requested: false,
            decision_requested: false,
        };
        let mut telemetry = SearchTelemetry::new(&config, "missing dense");
        telemetry.dense_failure = Some("dense_index_missing");
        let base = RetrievalOutcome::from_evidence(
            RequestedMode::Hybrid,
            RetrievalEvidence {
                executed_path: Some(aicx_retrieve::ExecutedPath::LexicalOnly),
                examined_count: Some(12),
                matched_count: 3,
                stale_evidence: false,
                fallback_reason: Some(crate::search_engine::SEMANTIC_NOT_BUILT_REASON.to_string()),
            },
        );
        let merged = telemetry.retrieval(base);
        assert_eq!(
            merged.fallback_reason.as_deref(),
            Some(crate::search_engine::SEMANTIC_NOT_BUILT_REASON)
        );
        assert_eq!(
            crate::search_engine::semantic_index_hint(&merged),
            Some(crate::search_engine::SEMANTIC_INDEX_HINT)
        );
    }
}
