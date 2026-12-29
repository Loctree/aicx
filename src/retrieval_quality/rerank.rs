// 𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍. with AI Agents by Vetcoders (c)2024-2026 LibraxisAI

use anyhow::{Result, anyhow, ensure};
use serde::Deserialize;
use serde_json::json;

use super::{Coverage, checked_query, config::Endpoint, http, model_batch};
use crate::rank::FuzzyResult;

#[derive(Deserialize)]
struct Ranked {
    index: usize,
    score: Option<f64>,
    relevance_score: Option<f64>,
}

#[derive(Deserialize)]
struct Response {
    results: Option<Vec<Ranked>>,
    data: Option<Vec<Ranked>>,
}

/// Relevance of each document to the query, in the order of the documents.
pub(super) async fn scores(
    endpoint: &Endpoint,
    query: &str,
    documents: &[String],
) -> Result<Vec<f64>> {
    let sent = documents.len();
    let response: Response = http::post(
        endpoint,
        &json!({
            "model": endpoint.model, "query": query,
            // Reranker servers use both names for the same requested limit.
            // MLX ignores top_n and otherwise silently returns only ten rows.
            "documents": documents, "top_n": sent, "top_k": sent,
        }),
    )
    .await?;
    let rows = response
        .results
        .or(response.data)
        .ok_or_else(|| anyhow!("missing rerank results"))?;
    ensure!(
        rows.len() == sent,
        "reranker returned an incomplete permutation"
    );
    let mut scores = vec![None; sent];
    for row in rows {
        let score = row
            .relevance_score
            .or(row.score)
            .filter(|s| s.is_finite())
            .ok_or_else(|| anyhow!("missing or invalid rerank score"))?;
        let slot = scores
            .get_mut(row.index)
            .ok_or_else(|| anyhow!("rerank index out of range"))?;
        ensure!(slot.replace(score).is_none(), "duplicate rerank index");
    }
    // As many rows as documents and none twice, so every slot is filled.
    Ok(scores.into_iter().flatten().collect())
}

/// Rerank the candidates whose evidence fits the per-document budget.
///
/// Only the fitting, redacted subset is sent. Reranked candidates come first
/// in score order; over-budget candidates keep their original relative
/// order after them. Fails only when no candidate fits (or the endpoint
/// misbehaves), so a partially covered pool still counts as applied.
pub(super) async fn reorder(
    endpoint: &Endpoint,
    query: &str,
    pool: &mut [FuzzyResult],
) -> Result<Coverage> {
    let batch = model_batch(pool, endpoint.max_doc_bytes)?;
    let sent = batch.documents.len();
    let scores = scores(endpoint, &checked_query(query)?, &batch.documents).await?;

    // Stable ties follow the original local order, even if the server shuffled its rows.
    // Validate the complete mapping before moving a single candidate.
    let mut ranked: Vec<_> = (0..sent).collect();
    ranked.sort_by(|&a, &b| {
        scores[b]
            .partial_cmp(&scores[a])
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    // Final order in pool indices: scored candidates by score, then every
    // skipped (over-budget) candidate in its original relative order.
    let mut is_scored = vec![false; pool.len()];
    for &index in &batch.indices {
        is_scored[index] = true;
    }
    let order = ranked
        .into_iter()
        .map(|position| batch.indices[position])
        .chain((0..pool.len()).filter(|&index| !is_scored[index]));
    let mut destination = vec![0; pool.len()];
    for (rank, index) in order.enumerate() {
        destination[index] = rank;
    }
    for i in 0..pool.len() {
        while destination[i] != i {
            let j = destination[i];
            pool.swap(i, j);
            destination.swap(i, j);
        }
    }
    Ok(batch.coverage())
}
