//! Lightweight zero-RAG deterministic related pages (~80 LOC on `cache.db`).
//! Combines inbound/outbound Markdown links, shared raw sources, shared collections,
//! and FTS5 title/token overlap with zero embeddings and zero LLM calls.
use super::{cache::CacheDb, types::*};
use rusqlite::params;
use std::collections::HashMap;

pub fn related_pages(cache: &CacheDb, rel_path: &str, limit: usize) -> Result<Vec<RelatedPage>> {
    let limit = limit.clamp(1, 20);
    let db = cache.connect()?;

    let title: String = match db.query_row(
        "SELECT title FROM wiki_pages WHERE rel_path=?1",
        [rel_path],
        |r| r.get(0),
    ) {
        Ok(t) => t,
        Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };

    let mut scores: HashMap<String, (f64, &'static str)> = HashMap::new();
    let mut bump = |target: String, delta: f64, reason: &'static str| {
        if target == rel_path {
            return;
        }
        scores
            .entry(target)
            .and_modify(|(s, r)| {
                if delta > *s {
                    *r = reason;
                }
                *s += delta;
            })
            .or_insert((delta, reason));
    };

    // 1. Direct outbound & inbound Markdown links.
    for sql in [
        "SELECT to_rel_path FROM wiki_links WHERE from_rel_path=?1",
        "SELECT from_rel_path FROM wiki_links WHERE to_rel_path=?1",
    ] {
        let mut stmt = db.prepare(sql)?;
        for row in stmt.query_map([rel_path], |r| r.get::<_, String>(0))? {
            bump(row?, 6.0, "linked");
        }
    }

    // 2. Shared raw sources.
    {
        let mut stmt = db.prepare(
            "SELECT DISTINCT b.wiki_rel_path
             FROM wiki_sources a
             JOIN wiki_sources b ON b.raw_rel_path = a.raw_rel_path
             WHERE a.wiki_rel_path = ?1 AND b.wiki_rel_path != ?1
             LIMIT 25",
        )?;
        for row in stmt.query_map([rel_path], |r| r.get::<_, String>(0))? {
            bump(row?, 4.0, "shared_source");
        }
    }

    // 3. Shared collections.
    {
        let mut stmt = db.prepare(
            "SELECT b.rel_path, count(*)
             FROM wiki_collections a
             JOIN wiki_collections b ON b.collection_id = a.collection_id
             WHERE a.rel_path = ?1 AND b.rel_path != ?1
             GROUP BY b.rel_path
             LIMIT 25",
        )?;
        for row in stmt.query_map([rel_path], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })? {
            let (path, count) = row?;
            bump(path, (count.min(3) as f64) * 2.0, "shared_collection");
        }
    }

    // 4. FTS5 title-token lexical overlap (tokens >= 3 Unicode chars).
    let tokens: Vec<String> = title
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| t.chars().count() >= 3)
        .take(4)
        .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
        .collect();
    if !tokens.is_empty() {
        let match_expr = tokens.join(" OR ");
        if let Ok(mut stmt) = db.prepare(
            "SELECT rel_path FROM wiki_fts WHERE wiki_fts MATCH ?1 AND rel_path != ?2
             ORDER BY bm25(wiki_fts, 0.0, 8.0, 3.0, 1.0, 2.0) ASC LIMIT 12",
        ) && let Ok(rows) =
            stmt.query_map(params![match_expr, rel_path], |r| r.get::<_, String>(0))
        {
            for (rank, row) in rows.flatten().enumerate() {
                bump(row, 2.5 / (1.0 + rank as f64 * 0.25), "keyword_overlap");
            }
        }
    }

    let mut ranked: Vec<(String, f64, &'static str)> =
        scores.into_iter().map(|(p, (s, r))| (p, s, r)).collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));

    let mut out = Vec::new();
    for (path, score, reason) in ranked.into_iter().take(limit) {
        if let Ok((page_id, t, summary)) = db.query_row(
            "SELECT page_id, title, summary FROM wiki_pages WHERE rel_path=?1",
            [&path],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            },
        ) {
            out.push(RelatedPage {
                record_key: RecordKey {
                    kind: RecordKind::Wiki,
                    id: page_id,
                    rel_path: path,
                },
                title: t,
                summary,
                reason: reason.into(),
                score,
            });
        }
    }
    Ok(out)
}
