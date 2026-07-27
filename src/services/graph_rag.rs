//! LLM-free knowledge-graph retrieval: query-time entity linking, bounded
//! multi-hop traversal over `kg_relationships`, and chunk scoring via the
//! chunk-level provenance in `kg_article_entities`. Everything here runs
//! against local SQLite only, so graph retrieval works fully offline.

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
};

use rusqlite::{Connection, params_from_iter, types::Value};

use crate::error::{AppError, run_blocking};

const STOP_WORDS: &[&str] = &[
    "the", "a", "an", "and", "or", "but", "in", "on", "at", "to", "for", "of", "with", "by",
    "from", "is", "are", "was", "were", "be", "been", "being", "have", "has", "had", "do", "does",
    "did", "will", "would", "could", "should", "may", "might", "can", "shall", "not", "no", "this",
    "that", "these", "those", "it", "its", "they", "them", "their", "what", "which", "who", "whom",
    "how", "when", "where", "why", "if", "then", "than", "so", "as",
];

const SCORE_EXACT: f64 = 1.0;
const SCORE_RESOLUTION_CACHE: f64 = 0.85;
const SCORE_ALIAS: f64 = 0.75;
const SCORE_SUBSTRING: f64 = 0.5;
const ARTICLE_LEVEL_FALLBACK_FACTOR: f64 = 0.25;

#[derive(Debug, Clone)]
pub struct GraphRetrievalOptions {
    pub max_seed_entities: usize,
    pub max_hops: u8,
    pub fanout_per_entity: usize,
    pub max_entities_total: usize,
    pub hop_decay: f64,
    /// Frontier nodes with more edges than this are kept as results but not
    /// expanded, so hub entities ("AI", "ethics") don't flood the frontier.
    pub hub_degree_cap: usize,
    pub max_synthesis_results: usize,
}

impl Default for GraphRetrievalOptions {
    fn default() -> Self {
        Self {
            max_seed_entities: 8,
            max_hops: 2,
            fanout_per_entity: 8,
            max_entities_total: 64,
            hop_decay: 0.5,
            hub_degree_cap: 150,
            max_synthesis_results: 3,
        }
    }
}

#[derive(Debug, Clone)]
pub struct LinkedEntity {
    pub id: i64,
    pub name: String,
    pub entity_type: String,
    pub mention_count: i64,
    pub score: f64,
}

#[derive(Debug, Clone)]
pub struct GraphEntity {
    pub id: i64,
    pub name: String,
    pub entity_type: String,
    pub score: f64,
    pub hop: u8,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct GraphEntityCard {
    pub name: String,
    pub entity_type: String,
    pub hop: u8,
    pub score: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub synthesis_summary: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct GraphRelationCard {
    pub source: String,
    pub target: String,
    pub relationship_type: String,
    pub weight: f64,
    pub hop: u8,
    pub article_count: i64,
    /// supports | contradicts | neutral | mixed, when classified.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stance: Option<String>,
}

fn count_article_refs(raw: Option<String>) -> i64 {
    raw.and_then(|s| serde_json::from_str::<Vec<serde_json::Value>>(&s).ok())
        .map(|v| v.len() as i64)
        .unwrap_or(0)
}

/// Serializable graph evidence attached to search responses so callers can
/// show which entities and relationships grounded the results.
#[derive(Debug, Clone, serde::Serialize)]
pub struct GraphSearchContext {
    pub entities: Vec<GraphEntityCard>,
    pub relationships: Vec<GraphRelationCard>,
}

pub struct GraphRetrievalOutcome {
    pub chunk_scores: Vec<(i64, f64)>,
    pub context: GraphSearchContext,
    /// Seed entity names, for keyword-query expansion.
    pub expanded_terms: Vec<String>,
}

/// Link → traverse → score chunks → attach syntheses, all in one blocking call.
pub async fn retrieve(
    database_path: Arc<PathBuf>,
    query: String,
    opts: GraphRetrievalOptions,
    chunk_limit: usize,
) -> Result<GraphRetrievalOutcome, AppError> {
    run_blocking(move || {
        let conn = crate::db::open_connection(&*database_path)?;
        let seeds = link_query_entities(&conn, &query, &opts)?;
        let (entities, relationships) = traverse_entities(&conn, &seeds, &opts)?;
        let chunk_scores = graph_chunk_scores(&conn, &entities, chunk_limit)?;
        let entity_cards = entity_synthesis_cards(&conn, &entities, opts.max_synthesis_results)?;
        let expanded_terms = seeds.iter().map(|seed| seed.name.clone()).collect();
        Ok(GraphRetrievalOutcome {
            chunk_scores,
            context: GraphSearchContext {
                entities: entity_cards,
                relationships,
            },
            expanded_terms,
        })
    })
    .await
}

fn content_tokens(query: &str) -> Vec<String> {
    query
        .split(|c: char| !c.is_alphanumeric() && c != '-')
        .map(|w| w.to_lowercase())
        .filter(|w| w.len() >= 2 && !STOP_WORDS.contains(&w.as_str()))
        .collect()
}

/// N-grams over the content tokens, longest first (3, 2, 1).
fn query_ngrams(tokens: &[String]) -> Vec<String> {
    let mut grams = Vec::new();
    for n in (1..=3usize).rev() {
        if tokens.len() < n {
            continue;
        }
        for window in tokens.windows(n) {
            grams.push(window.join(" "));
        }
    }
    grams.dedup();
    grams
}

fn is_multiword(gram: &str) -> bool {
    gram.contains(' ')
}

/// Match query n-grams against KG entities without any model call: exact
/// canonical names, cached LLM resolution decisions, aliases, then substring
/// fallback. Longer n-gram matches subsume their constituent unigrams.
pub fn link_query_entities(
    conn: &Connection,
    query: &str,
    opts: &GraphRetrievalOptions,
) -> Result<Vec<LinkedEntity>, anyhow::Error> {
    let tokens = content_tokens(query);
    if tokens.is_empty() {
        return Ok(Vec::new());
    }
    let grams = query_ngrams(&tokens);

    // (entity, score, gram that produced the match)
    let mut candidates: Vec<(LinkedEntity, String)> = Vec::new();

    // 1. Exact canonical-name match (uses idx_kg_entities_name_lower).
    {
        let placeholders = vec!["?"; grams.len()].join(", ");
        let sql = format!(
            "SELECT id, canonical_name, entity_type, mention_count, LOWER(canonical_name)
             FROM kg_entities
             WHERE LOWER(canonical_name) IN ({placeholders})"
        );
        let params: Vec<Value> = grams.iter().cloned().map(Value::Text).collect();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params.iter()), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<i64>>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?;
        for row in rows {
            let (id, name, entity_type, mention_count, matched_gram) = row?;
            candidates.push((
                LinkedEntity {
                    id,
                    name,
                    entity_type: entity_type.unwrap_or_else(|| "UNKNOWN".to_string()),
                    mention_count: mention_count.unwrap_or(0),
                    score: SCORE_EXACT,
                },
                matched_gram,
            ));
        }
    }

    // 2. Resolution cache: build-time LLM entity-resolution decisions, reused
    //    offline at query time.
    {
        let placeholders = vec!["?"; grams.len()].join(", ");
        let sql = format!(
            "SELECT DISTINCT e.id, e.canonical_name, e.entity_type, e.mention_count,
                    COALESCE(c.confidence, 1.0), LOWER(c.query_name)
             FROM kg_resolution_cache c
             JOIN kg_entities e ON e.id = c.matched_entity_id
             WHERE c.is_match = 1
               AND c.matched_entity_id IS NOT NULL
               AND LOWER(c.query_name) IN ({placeholders})"
        );
        let params: Vec<Value> = grams.iter().cloned().map(Value::Text).collect();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params.iter()), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<i64>>(3)?,
                row.get::<_, f64>(4)?,
                row.get::<_, String>(5)?,
            ))
        })?;
        for row in rows {
            let (id, name, entity_type, mention_count, confidence, matched_gram) = row?;
            candidates.push((
                LinkedEntity {
                    id,
                    name,
                    entity_type: entity_type.unwrap_or_else(|| "UNKNOWN".to_string()),
                    mention_count: mention_count.unwrap_or(0),
                    score: SCORE_RESOLUTION_CACHE * confidence,
                },
                matched_gram,
            ));
        }
    }

    // 3. Alias match: exact lookup against the normalized alias table. Keep
    //    the 4+ char gram filter so stopword-ish short tokens don't link.
    let like_grams: Vec<&String> = grams.iter().filter(|g| g.len() >= 4).collect();
    if !like_grams.is_empty() {
        let placeholders = vec!["?"; like_grams.len()].join(", ");
        let sql = format!(
            "SELECT ea.alias_norm, e.id, e.canonical_name, e.entity_type, e.mention_count
             FROM entity_aliases ea
             JOIN kg_entities e ON e.id = ea.entity_id
             WHERE ea.alias_norm IN ({placeholders})"
        );
        let params: Vec<Value> = like_grams
            .iter()
            .map(|g| Value::Text((*g).clone()))
            .collect();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params.iter()), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<i64>>(4)?,
            ))
        })?;
        for row in rows {
            let (matched_gram, id, name, entity_type, mention_count) = row?;
            candidates.push((
                LinkedEntity {
                    id,
                    name,
                    entity_type: entity_type.unwrap_or_else(|| "UNKNOWN".to_string()),
                    mention_count: mention_count.unwrap_or(0),
                    score: SCORE_ALIAS,
                },
                matched_gram,
            ));
        }
    }

    // 4. Substring fallback on canonical names, only when the stronger matchers
    //    left us short of seeds.
    let strong_ids: HashSet<i64> = candidates.iter().map(|(e, _)| e.id).collect();
    if strong_ids.len() < opts.max_seed_entities && !like_grams.is_empty() {
        let clauses: Vec<String> = (1..=like_grams.len())
            .map(|i| format!("LOWER(canonical_name) LIKE ?{i}"))
            .collect();
        let limit_idx = like_grams.len() + 1;
        let sql = format!(
            "SELECT id, canonical_name, entity_type, mention_count, LOWER(canonical_name)
             FROM kg_entities WHERE {}
             ORDER BY mention_count DESC
             LIMIT ?{limit_idx}",
            clauses.join(" OR ")
        );
        let mut params: Vec<Value> = like_grams
            .iter()
            .map(|g| Value::Text(format!("%{g}%")))
            .collect();
        params.push(Value::Integer(opts.max_seed_entities as i64));
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params.iter()), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<i64>>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?;
        for row in rows {
            let (id, name, entity_type, mention_count, name_lower) = row?;
            if strong_ids.contains(&id) {
                continue;
            }
            let Some(matched_gram) = like_grams
                .iter()
                .filter(|g| name_lower.contains(g.as_str()))
                .max_by_key(|g| g.len())
            else {
                continue;
            };
            candidates.push((
                LinkedEntity {
                    id,
                    name,
                    entity_type: entity_type.unwrap_or_else(|| "UNKNOWN".to_string()),
                    mention_count: mention_count.unwrap_or(0),
                    score: SCORE_SUBSTRING,
                },
                (*matched_gram).clone(),
            ));
        }
    }

    // Subsumption: a unigram match loses to any multi-word gram match that
    // contains that unigram ("machine learning" beats "machine" + "learning").
    let matched_multiword: Vec<String> = candidates
        .iter()
        .filter(|(_, gram)| is_multiword(gram))
        .map(|(_, gram)| gram.clone())
        .collect();
    let mut best: HashMap<i64, LinkedEntity> = HashMap::new();
    for (entity, gram) in candidates {
        if !is_multiword(&gram)
            && matched_multiword
                .iter()
                .any(|mw| mw != &gram && mw.split(' ').any(|w| w == gram))
        {
            continue;
        }
        best.entry(entity.id)
            .and_modify(|existing| {
                if entity.score > existing.score {
                    *existing = entity.clone();
                }
            })
            .or_insert(entity);
    }

    let mut seeds: Vec<LinkedEntity> = best.into_values().collect();
    seeds.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(b.mention_count.cmp(&a.mention_count))
            .then(a.name.cmp(&b.name))
    });
    seeds.truncate(opts.max_seed_entities);
    Ok(seeds)
}

/// Bounded BFS over `kg_relationships`: one batched query per hop, per-node
/// fan-out cap, hub-degree cap, global entity cap, multiplicative hop decay.
/// Multi-path entities keep their best score. Returns the entities reached and
/// the relationship edges actually traversed (for citation display).
pub fn traverse_entities(
    conn: &Connection,
    seeds: &[LinkedEntity],
    opts: &GraphRetrievalOptions,
) -> Result<(Vec<GraphEntity>, Vec<GraphRelationCard>), anyhow::Error> {
    let mut visited: HashMap<i64, GraphEntity> = HashMap::new();
    for seed in seeds {
        visited.insert(
            seed.id,
            GraphEntity {
                id: seed.id,
                name: seed.name.clone(),
                entity_type: seed.entity_type.clone(),
                score: seed.score,
                hop: 0,
            },
        );
    }
    let mut relation_cards: Vec<GraphRelationCard> = Vec::new();
    let mut seen_edges: HashSet<(i64, i64, String)> = HashSet::new();
    let mut frontier: Vec<i64> = seeds.iter().map(|s| s.id).collect();

    for hop in 1..=opts.max_hops {
        if frontier.is_empty() || visited.len() >= opts.max_entities_total {
            break;
        }

        let placeholders = vec!["?"; frontier.len()].join(", ");
        let sql = format!(
            "SELECT r.source_entity_id, r.target_entity_id, r.relationship_type,
                    COALESCE(r.weight, 1.0),
                    es.canonical_name, es.entity_type,
                    et.canonical_name, et.entity_type,
                    r.source_articles_json, r.stance
             FROM kg_relationships r
             JOIN kg_entities es ON es.id = r.source_entity_id
             JOIN kg_entities et ON et.id = r.target_entity_id
             WHERE r.source_entity_id IN ({placeholders})
                OR r.target_entity_id IN ({placeholders})"
        );
        let mut params: Vec<Value> = frontier.iter().copied().map(Value::Integer).collect();
        params.extend(frontier.iter().copied().map(Value::Integer));
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params.iter()), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, f64>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, Option<String>>(8)?,
                row.get::<_, Option<String>>(9)?,
            ))
        })?;

        struct Edge {
            other_id: i64,
            other_name: String,
            other_type: String,
            source_name: String,
            target_name: String,
            source_id: i64,
            target_id: i64,
            relationship_type: String,
            weight: f64,
            article_count: i64,
            stance: Option<String>,
        }
        let frontier_set: HashSet<i64> = frontier.iter().copied().collect();
        let mut adjacency: HashMap<i64, Vec<Edge>> = HashMap::new();
        for row in rows {
            let (
                src_id,
                tgt_id,
                rel_type,
                weight,
                src_name,
                src_type,
                tgt_name,
                tgt_type,
                articles,
                stance,
            ) = row?;
            // An edge whose two ends are both in the frontier expands nothing,
            // but attribute it to one end so it still shows as evidence.
            let (node, other_id, other_name, other_type) = if frontier_set.contains(&src_id) {
                (src_id, tgt_id, tgt_name.clone(), tgt_type)
            } else {
                (tgt_id, src_id, src_name.clone(), src_type)
            };
            adjacency.entry(node).or_default().push(Edge {
                other_id,
                other_name,
                other_type: other_type.unwrap_or_else(|| "UNKNOWN".to_string()),
                source_name: src_name,
                target_name: tgt_name,
                source_id: src_id,
                target_id: tgt_id,
                relationship_type: rel_type,
                weight,
                article_count: count_article_refs(articles),
                stance,
            });
        }

        let mut next_frontier: Vec<i64> = Vec::new();
        for node in &frontier {
            let Some(edges) = adjacency.get_mut(node) else {
                continue;
            };
            if edges.len() > opts.hub_degree_cap {
                continue;
            }
            let parent_score = visited.get(node).map(|e| e.score).unwrap_or(0.0);
            edges.sort_by(|a, b| {
                b.weight
                    .partial_cmp(&a.weight)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            for edge in edges.iter().take(opts.fanout_per_entity) {
                let edge_factor = edge.weight / (edge.weight + 1.0);
                let score = parent_score * opts.hop_decay * edge_factor;

                if seen_edges.insert((
                    edge.source_id,
                    edge.target_id,
                    edge.relationship_type.clone(),
                )) {
                    relation_cards.push(GraphRelationCard {
                        source: edge.source_name.clone(),
                        target: edge.target_name.clone(),
                        relationship_type: edge.relationship_type.clone(),
                        weight: edge.weight,
                        hop,
                        article_count: edge.article_count,
                        stance: edge.stance.clone(),
                    });
                }

                match visited.get_mut(&edge.other_id) {
                    Some(existing) => {
                        if score > existing.score {
                            existing.score = score;
                        }
                    }
                    None => {
                        if visited.len() >= opts.max_entities_total {
                            continue;
                        }
                        visited.insert(
                            edge.other_id,
                            GraphEntity {
                                id: edge.other_id,
                                name: edge.other_name.clone(),
                                entity_type: edge.other_type.clone(),
                                score,
                                hop,
                            },
                        );
                        next_frontier.push(edge.other_id);
                    }
                }
            }
        }
        frontier = next_frontier;
    }

    let mut entities: Vec<GraphEntity> = visited.into_values().collect();
    entities.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.hop.cmp(&b.hop))
            .then(a.name.cmp(&b.name))
    });
    Ok((entities, relation_cards))
}

/// Score chunks by summing the scores of the distinct graph entities mentioned
/// in them, using chunk-level provenance (`kg_article_entities.chunk_index`).
/// Entities with no chunk-level rows (older extractions) fall back to all
/// chunks of their mentioning articles at a reduced weight.
pub fn graph_chunk_scores(
    conn: &Connection,
    entities: &[GraphEntity],
    limit: usize,
) -> Result<Vec<(i64, f64)>, anyhow::Error> {
    if entities.is_empty() {
        return Ok(Vec::new());
    }
    let score_by_id: HashMap<i64, f64> = entities.iter().map(|e| (e.id, e.score)).collect();
    let entity_ids: Vec<i64> = entities.iter().map(|e| e.id).collect();
    let placeholders = vec!["?"; entity_ids.len()].join(", ");
    let params: Vec<Value> = entity_ids.iter().copied().map(Value::Integer).collect();

    // chunk_id -> distinct entities that mention it.
    let mut chunk_entities: HashMap<i64, HashSet<i64>> = HashMap::new();
    let mut entities_with_chunk_hits: HashSet<i64> = HashSet::new();
    {
        let sql = format!(
            "SELECT kae.entity_id, ac.id
             FROM kg_article_entities kae
             JOIN article_chunks ac
               ON ac.article_uid = kae.article_uid
              AND ac.chunk_index = kae.chunk_index
             WHERE kae.entity_id IN ({placeholders})"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params.iter()), |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (entity_id, chunk_id) = row?;
            chunk_entities.entry(chunk_id).or_default().insert(entity_id);
            entities_with_chunk_hits.insert(entity_id);
        }
    }

    let mut scores: HashMap<i64, f64> = HashMap::new();
    for (chunk_id, entity_set) in &chunk_entities {
        let score: f64 = entity_set
            .iter()
            .filter_map(|id| score_by_id.get(id))
            .sum();
        scores.insert(*chunk_id, score);
    }

    // Article-level fallback for entities that never matched at chunk level.
    let fallback_ids: Vec<i64> = entity_ids
        .iter()
        .copied()
        .filter(|id| !entities_with_chunk_hits.contains(id))
        .collect();
    if !fallback_ids.is_empty() {
        let placeholders = vec!["?"; fallback_ids.len()].join(", ");
        let sql = format!(
            "SELECT DISTINCT kae.entity_id, ac.id
             FROM kg_article_entities kae
             JOIN article_chunks ac ON ac.article_uid = kae.article_uid
             WHERE kae.entity_id IN ({placeholders})"
        );
        let params: Vec<Value> = fallback_ids.iter().copied().map(Value::Integer).collect();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params.iter()), |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (entity_id, chunk_id) = row?;
            let contribution = score_by_id.get(&entity_id).copied().unwrap_or(0.0)
                * ARTICLE_LEVEL_FALLBACK_FACTOR;
            *scores.entry(chunk_id).or_insert(0.0) += contribution;
        }
    }

    let mut ranked: Vec<(i64, f64)> = scores.into_iter().collect();
    ranked.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.0.cmp(&b.0))
    });
    ranked.truncate(limit);
    Ok(ranked)
}

/// Entity cards for the graph context: every traversed entity, with build-time
/// synthesis summaries attached to the top-scored few.
pub fn entity_synthesis_cards(
    conn: &Connection,
    entities: &[GraphEntity],
    max_syntheses: usize,
) -> Result<Vec<GraphEntityCard>, anyhow::Error> {
    if entities.is_empty() {
        return Ok(Vec::new());
    }
    let top_ids: Vec<i64> = entities.iter().take(max_syntheses).map(|e| e.id).collect();
    let mut summaries: HashMap<i64, String> = HashMap::new();
    if !top_ids.is_empty() {
        let placeholders = vec!["?"; top_ids.len()].join(", ");
        let sql = format!(
            "SELECT entity_id, summary FROM kg_entity_syntheses
             WHERE entity_id IN ({placeholders}) AND TRIM(COALESCE(summary, '')) != ''"
        );
        let params: Vec<Value> = top_ids.iter().copied().map(Value::Integer).collect();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params.iter()), |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (entity_id, summary) = row?;
            summaries.insert(entity_id, summary);
        }
    }

    Ok(entities
        .iter()
        .map(|entity| GraphEntityCard {
            name: entity.name.clone(),
            entity_type: entity.entity_type.clone(),
            hop: entity.hop,
            score: entity.score,
            synthesis_summary: summaries.remove(&entity.id),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;

    fn test_db() -> Connection {
        let conn = Connection::open_in_memory().expect("in-memory db");
        conn.execute_batch(
            "
            CREATE TABLE kg_entities (
                id INTEGER PRIMARY KEY,
                canonical_name TEXT NOT NULL,
                entity_type TEXT,
                description TEXT,
                aliases_json TEXT DEFAULT '[]',
                mention_count INTEGER DEFAULT 1
            );
            CREATE TABLE kg_relationships (
                source_entity_id INTEGER NOT NULL,
                target_entity_id INTEGER NOT NULL,
                relationship_type TEXT NOT NULL,
                weight REAL DEFAULT 1.0,
                source_articles_json TEXT DEFAULT '[]',
                stance TEXT
            );
            CREATE TABLE kg_article_entities (
                article_uid TEXT NOT NULL,
                entity_id INTEGER NOT NULL,
                chunk_index INTEGER DEFAULT 0
            );
            CREATE TABLE article_chunks (
                id INTEGER PRIMARY KEY,
                article_uid TEXT NOT NULL,
                chunk_index INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE kg_resolution_cache (
                query_name TEXT NOT NULL,
                query_type TEXT NOT NULL,
                candidate_id INTEGER NOT NULL,
                is_match INTEGER NOT NULL,
                matched_entity_id INTEGER,
                confidence REAL
            );
            CREATE TABLE entity_aliases (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                entity_id INTEGER NOT NULL,
                alias TEXT NOT NULL,
                alias_norm TEXT NOT NULL,
                UNIQUE(entity_id, alias_norm)
            );
            CREATE TABLE kg_entity_syntheses (
                entity_id INTEGER NOT NULL UNIQUE,
                summary TEXT NOT NULL DEFAULT ''
            );
            ",
        )
        .expect("schema");
        conn
    }

    fn insert_entity(conn: &Connection, id: i64, name: &str, mention_count: i64) {
        conn.execute(
            "INSERT INTO kg_entities (id, canonical_name, entity_type, mention_count)
             VALUES (?1, ?2, 'CONCEPT', ?3)",
            params![id, name, mention_count],
        )
        .expect("entity");
    }

    fn insert_edge(conn: &Connection, source: i64, target: i64, weight: f64) {
        conn.execute(
            "INSERT INTO kg_relationships (source_entity_id, target_entity_id, relationship_type, weight)
             VALUES (?1, ?2, 'related_to', ?3)",
            params![source, target, weight],
        )
        .expect("edge");
    }

    fn seed(id: i64, name: &str, score: f64) -> LinkedEntity {
        LinkedEntity {
            id,
            name: name.to_string(),
            entity_type: "CONCEPT".to_string(),
            mention_count: 1,
            score,
        }
    }

    #[test]
    fn linking_exact_match_scores_highest() {
        let conn = test_db();
        insert_entity(&conn, 1, "Clinical AI", 10);
        insert_entity(&conn, 2, "Informed Consent", 5);

        let opts = GraphRetrievalOptions::default();
        let seeds = link_query_entities(&conn, "clinical AI and informed consent", &opts)
            .expect("link");
        assert_eq!(seeds.len(), 2);
        assert!(seeds.iter().all(|s| (s.score - SCORE_EXACT).abs() < 1e-9));
    }

    #[test]
    fn linking_uses_resolution_cache_with_confidence() {
        let conn = test_db();
        insert_entity(&conn, 1, "Artificial Intelligence", 10);
        conn.execute(
            "INSERT INTO kg_resolution_cache
                (query_name, query_type, candidate_id, is_match, matched_entity_id, confidence)
             VALUES ('machine intelligence', 'CONCEPT', 1, 1, 1, 0.9)",
            [],
        )
        .expect("cache row");
        // A rejected resolution must not link.
        insert_entity(&conn, 2, "Machine Shop", 3);
        conn.execute(
            "INSERT INTO kg_resolution_cache
                (query_name, query_type, candidate_id, is_match, matched_entity_id, confidence)
             VALUES ('machine intelligence', 'CONCEPT', 2, 0, 2, 0.9)",
            [],
        )
        .expect("cache row");

        let opts = GraphRetrievalOptions::default();
        let seeds =
            link_query_entities(&conn, "machine intelligence", &opts).expect("link");
        assert_eq!(seeds.len(), 1);
        assert_eq!(seeds[0].id, 1);
        assert!((seeds[0].score - SCORE_RESOLUTION_CACHE * 0.9).abs() < 1e-9);
    }

    #[test]
    fn linking_matches_aliases() {
        let conn = test_db();
        insert_entity(&conn, 1, "Artificial Intelligence", 10);
        conn.execute(
            "INSERT INTO entity_aliases (entity_id, alias, alias_norm)
             VALUES (1, 'Machine Intelligence', 'machine intelligence')",
            [],
        )
        .expect("alias");

        let opts = GraphRetrievalOptions::default();
        let seeds =
            link_query_entities(&conn, "machine intelligence", &opts).expect("link");
        assert_eq!(seeds.len(), 1);
        assert!((seeds[0].score - SCORE_ALIAS).abs() < 1e-9);
    }

    #[test]
    fn linking_alias_requires_exact_normalized_match() {
        let conn = test_db();
        insert_entity(&conn, 1, "Computer Program Ethics", 10);
        conn.execute(
            "INSERT INTO entity_aliases (entity_id, alias, alias_norm)
             VALUES (1, 'program ethics', 'program ethics')",
            [],
        )
        .expect("alias");

        // "programming" must NOT substring-match the "program ethics" alias
        // (the old JSON LIKE matching would have).
        let opts = GraphRetrievalOptions::default();
        let seeds = link_query_entities(&conn, "programming", &opts).expect("link");
        assert!(seeds.iter().all(|s| (s.score - SCORE_ALIAS).abs() > 1e-9));
    }

    #[test]
    fn linking_multiword_match_subsumes_unigrams() {
        let conn = test_db();
        insert_entity(&conn, 1, "Machine Learning", 10);
        insert_entity(&conn, 2, "Machine", 20);

        let opts = GraphRetrievalOptions::default();
        let seeds = link_query_entities(&conn, "machine learning ethics", &opts).expect("link");
        assert_eq!(seeds.iter().filter(|s| s.id == 2).count(), 0);
        assert_eq!(seeds[0].id, 1);
    }

    #[test]
    fn linking_stop_words_only_returns_empty() {
        let conn = test_db();
        insert_entity(&conn, 1, "The", 10);
        let opts = GraphRetrievalOptions::default();
        let seeds = link_query_entities(&conn, "the and of", &opts).expect("link");
        assert!(seeds.is_empty());
    }

    #[test]
    fn linking_truncates_by_score_then_mentions() {
        let conn = test_db();
        for id in 1..=12 {
            insert_entity(&conn, id, &format!("consent form {id}"), id);
        }
        let opts = GraphRetrievalOptions {
            max_seed_entities: 3,
            ..Default::default()
        };
        let seeds = link_query_entities(&conn, "consent", &opts).expect("link");
        assert_eq!(seeds.len(), 3);
        // Substring fallback ranks by mention_count.
        assert!(seeds[0].mention_count >= seeds[1].mention_count);
        assert!(seeds[1].mention_count >= seeds[2].mention_count);
    }

    #[test]
    fn traversal_applies_hop_decay() {
        let conn = test_db();
        insert_entity(&conn, 1, "Seed", 10);
        insert_entity(&conn, 2, "Hop One", 10);
        insert_entity(&conn, 3, "Hop Two", 10);
        insert_edge(&conn, 1, 2, 1.0);
        insert_edge(&conn, 2, 3, 1.0);

        let opts = GraphRetrievalOptions::default();
        let (entities, relations) =
            traverse_entities(&conn, &[seed(1, "Seed", 1.0)], &opts).expect("traverse");
        assert_eq!(entities.len(), 3);
        let by_id: HashMap<i64, &GraphEntity> = entities.iter().map(|e| (e.id, e)).collect();
        assert_eq!(by_id[&1].hop, 0);
        assert_eq!(by_id[&2].hop, 1);
        assert_eq!(by_id[&3].hop, 2);
        assert!(by_id[&1].score > by_id[&2].score);
        assert!(by_id[&2].score > by_id[&3].score);
        assert_eq!(relations.len(), 2);
    }

    #[test]
    fn traversal_fanout_keeps_heaviest_edges() {
        let conn = test_db();
        insert_entity(&conn, 1, "Seed", 10);
        for id in 2..=6 {
            insert_entity(&conn, id, &format!("Neighbor {id}"), 1);
            insert_edge(&conn, 1, id, id as f64);
        }
        let opts = GraphRetrievalOptions {
            fanout_per_entity: 2,
            max_hops: 1,
            ..Default::default()
        };
        let (entities, _) =
            traverse_entities(&conn, &[seed(1, "Seed", 1.0)], &opts).expect("traverse");
        let reached: HashSet<i64> = entities.iter().map(|e| e.id).collect();
        // Heaviest edges go to entities 6 and 5.
        assert_eq!(reached, HashSet::from([1, 5, 6]));
    }

    #[test]
    fn traversal_skips_hub_expansion() {
        let conn = test_db();
        insert_entity(&conn, 1, "Hub", 100);
        for id in 2..=6 {
            insert_entity(&conn, id, &format!("Spoke {id}"), 1);
            insert_edge(&conn, 1, id, 1.0);
        }
        let opts = GraphRetrievalOptions {
            hub_degree_cap: 3,
            ..Default::default()
        };
        let (entities, _) =
            traverse_entities(&conn, &[seed(1, "Hub", 1.0)], &opts).expect("traverse");
        // Hub exceeds the degree cap, so it stays a seed but expands nothing.
        assert_eq!(entities.len(), 1);
        assert_eq!(entities[0].id, 1);
    }

    #[test]
    fn traversal_terminates_on_cycles() {
        let conn = test_db();
        insert_entity(&conn, 1, "A", 10);
        insert_entity(&conn, 2, "B", 10);
        insert_edge(&conn, 1, 2, 1.0);
        insert_edge(&conn, 2, 1, 1.0);

        let opts = GraphRetrievalOptions::default();
        let (entities, _) =
            traverse_entities(&conn, &[seed(1, "A", 1.0)], &opts).expect("traverse");
        assert_eq!(entities.len(), 2);
    }

    #[test]
    fn traversal_multi_path_keeps_max_score() {
        let conn = test_db();
        insert_entity(&conn, 1, "Seed A", 10);
        insert_entity(&conn, 2, "Seed B", 10);
        insert_entity(&conn, 3, "Shared", 10);
        insert_edge(&conn, 1, 3, 1.0); // from strong seed
        insert_edge(&conn, 2, 3, 1.0); // from weak seed

        let opts = GraphRetrievalOptions::default();
        let (entities, _) = traverse_entities(
            &conn,
            &[seed(1, "Seed A", 1.0), seed(2, "Seed B", 0.2)],
            &opts,
        )
        .expect("traverse");
        let shared = entities.iter().find(|e| e.id == 3).expect("shared entity");
        let expected = 1.0 * opts.hop_decay * (1.0 / 2.0);
        assert!((shared.score - expected).abs() < 1e-9);
    }

    #[test]
    fn traversal_zero_hops_returns_seeds_only() {
        let conn = test_db();
        insert_entity(&conn, 1, "Seed", 10);
        insert_entity(&conn, 2, "Neighbor", 10);
        insert_edge(&conn, 1, 2, 1.0);

        let opts = GraphRetrievalOptions {
            max_hops: 0,
            ..Default::default()
        };
        let (entities, relations) =
            traverse_entities(&conn, &[seed(1, "Seed", 1.0)], &opts).expect("traverse");
        assert_eq!(entities.len(), 1);
        assert!(relations.is_empty());
    }

    #[test]
    fn chunk_scores_sum_distinct_entities() {
        let conn = test_db();
        conn.execute_batch(
            "
            INSERT INTO article_chunks (id, article_uid, chunk_index) VALUES
                (10, 'a1', 0), (11, 'a1', 1);
            INSERT INTO kg_article_entities (article_uid, entity_id, chunk_index) VALUES
                ('a1', 1, 0), ('a1', 2, 0), ('a1', 1, 1);
            ",
        )
        .expect("fixtures");
        let entities = vec![
            GraphEntity { id: 1, name: "E1".into(), entity_type: "CONCEPT".into(), score: 1.0, hop: 0 },
            GraphEntity { id: 2, name: "E2".into(), entity_type: "CONCEPT".into(), score: 0.5, hop: 1 },
        ];
        let ranked = graph_chunk_scores(&conn, &entities, 10).expect("scores");
        assert_eq!(ranked[0], (10, 1.5)); // both entities
        assert_eq!(ranked[1], (11, 1.0)); // only entity 1
    }

    #[test]
    fn chunk_scores_article_fallback_is_weaker() {
        let conn = test_db();
        conn.execute_batch(
            "
            INSERT INTO article_chunks (id, article_uid, chunk_index) VALUES
                (10, 'a1', 0), (11, 'a1', 1);
            -- chunk_index 99 matches no chunk row: entity 1 only has article-level evidence.
            INSERT INTO kg_article_entities (article_uid, entity_id, chunk_index) VALUES
                ('a1', 1, 99);
            ",
        )
        .expect("fixtures");
        let entities = vec![GraphEntity {
            id: 1,
            name: "E1".into(),
            entity_type: "CONCEPT".into(),
            score: 1.0,
            hop: 0,
        }];
        let ranked = graph_chunk_scores(&conn, &entities, 10).expect("scores");
        assert_eq!(ranked.len(), 2);
        for (_, score) in ranked {
            assert!((score - ARTICLE_LEVEL_FALLBACK_FACTOR).abs() < 1e-9);
        }
    }

    #[test]
    fn chunk_scores_respect_limit() {
        let conn = test_db();
        for i in 0..5 {
            conn.execute(
                "INSERT INTO article_chunks (id, article_uid, chunk_index) VALUES (?1, 'a1', ?2)",
                params![10 + i, i],
            )
            .expect("chunk");
            conn.execute(
                "INSERT INTO kg_article_entities (article_uid, entity_id, chunk_index)
                 VALUES ('a1', 1, ?1)",
                params![i],
            )
            .expect("mention");
        }
        let entities = vec![GraphEntity {
            id: 1,
            name: "E1".into(),
            entity_type: "CONCEPT".into(),
            score: 1.0,
            hop: 0,
        }];
        let ranked = graph_chunk_scores(&conn, &entities, 2).expect("scores");
        assert_eq!(ranked.len(), 2);
    }

    #[test]
    fn synthesis_cards_attach_summaries_to_top_entities() {
        let conn = test_db();
        conn.execute_batch(
            "
            INSERT INTO kg_entity_syntheses (entity_id, summary) VALUES
                (1, 'Summary one'), (2, 'Summary two');
            ",
        )
        .expect("fixtures");
        let entities = vec![
            GraphEntity { id: 1, name: "E1".into(), entity_type: "CONCEPT".into(), score: 1.0, hop: 0 },
            GraphEntity { id: 2, name: "E2".into(), entity_type: "CONCEPT".into(), score: 0.5, hop: 1 },
        ];
        let cards = entity_synthesis_cards(&conn, &entities, 1).expect("cards");
        assert_eq!(cards.len(), 2);
        assert_eq!(cards[0].synthesis_summary.as_deref(), Some("Summary one"));
        assert!(cards[1].synthesis_summary.is_none());
    }
}
