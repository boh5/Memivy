//! Deterministic, lossless YAML frontmatter parser & serializer for `raw/` and `wiki/`
//! Markdown files, plus Markdown link extraction via `pulldown-cmark`.
use super::{layout, types::*};
use crate::fs_util::{normalize_nfc, normalize_rel_path, sha256_hex};
use pulldown_cmark::{Event, Parser, Tag};

/// Maximum Unicode scalar characters for a `wiki/` page's `summary` field.
pub const MAX_SUMMARY_CHARS: usize = 80;

/// Result of splitting a Markdown document into optional YAML frontmatter block and body.
#[derive(Debug, PartialEq, Eq)]
pub struct SplitFrontmatter<'a> {
    pub yaml: Option<&'a str>,
    pub body: &'a str,
}

/// Split optional UTF-8 BOM + byte-0 `---\n ... \n---(\n|EOF)` frontmatter cleanly.
pub fn split_frontmatter(input: &str) -> SplitFrontmatter<'_> {
    let text = input.strip_prefix('\u{feff}').unwrap_or(input);
    let after_open = if let Some(rest) = text.strip_prefix("---\n") {
        rest
    } else if let Some(rest) = text.strip_prefix("---\r\n") {
        rest
    } else {
        return SplitFrontmatter {
            yaml: None,
            body: text,
        };
    };

    // Handle immediate empty frontmatter `---\n---`.
    if let Some(rest) = after_open
        .strip_prefix("---\r\n")
        .or_else(|| after_open.strip_prefix("---\n"))
    {
        return SplitFrontmatter {
            yaml: Some(""),
            body: trim_leading_blank_line(rest),
        };
    }
    if after_open == "---" {
        return SplitFrontmatter {
            yaml: Some(""),
            body: "",
        };
    }

    let mut offset = 0usize;
    for line in after_open.split_inclusive('\n') {
        let stripped = line.trim_end_matches(['\r', '\n']);
        if stripped == "---" {
            let yaml = &after_open[..offset];
            let body_raw = &after_open[offset + line.len()..];
            return SplitFrontmatter {
                yaml: Some(yaml),
                body: trim_leading_blank_line(body_raw),
            };
        }
        offset += line.len();
    }
    // Unclosed frontmatter -> treat entire file as body so broken external files never vanish.
    SplitFrontmatter {
        yaml: None,
        body: text,
    }
}

fn trim_leading_blank_line(s: &str) -> &str {
    if let Some(rest) = s.strip_prefix("\r\n") {
        rest
    } else if let Some(rest) = s.strip_prefix('\n') {
        rest
    } else {
        s
    }
}

/// Parsed top-level YAML entry.
#[derive(Debug, Clone)]
enum YamlValue {
    Scalar(String),
    List(Vec<String>),
    RawBlock(String),
}

/// Parse top-level YAML keys from a frontmatter block without losing unknown/complex keys.
fn parse_yaml_entries(yaml: &str) -> std::result::Result<Vec<(String, YamlValue)>, &'static str> {
    let lines: Vec<&str> = yaml.lines().collect();
    let mut entries = Vec::new();
    let mut i = 0usize;
    while i < lines.len() {
        let line = lines[i].trim_end_matches('\r');
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            i += 1;
            continue;
        }
        // Top-level keys must not be indented.
        if line.starts_with(' ') || line.starts_with('\t') {
            return Err("unexpected_indent");
        }
        let Some((key_raw, val_raw)) = line.split_once(':') else {
            return Err("missing_colon");
        };
        let key = key_raw.trim();
        if key.is_empty()
            || !key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Err("invalid_key");
        }
        let rest = val_raw.trim();

        // Collect any indented continuation lines belonging to this key.
        let mut block_lines = Vec::new();
        let mut j = i + 1;
        while j < lines.len() {
            let next = lines[j].trim_end_matches('\r');
            if next.trim().is_empty() {
                // Keep blank line only if followed by another indented line.
                if j + 1 < lines.len()
                    && (lines[j + 1].starts_with(' ') || lines[j + 1].starts_with('\t'))
                {
                    block_lines.push(next);
                    j += 1;
                    continue;
                }
                break;
            }
            if next.starts_with(' ') || next.starts_with('\t') {
                block_lines.push(next);
                j += 1;
            } else {
                break;
            }
        }

        if rest.is_empty() && !block_lines.is_empty() {
            // Check if all non-blank continuation lines are simple `- item` list items.
            let mut items = Vec::new();
            let mut all_list = true;
            for bl in &block_lines {
                let bt = bl.trim();
                if bt.is_empty() || bt.starts_with('#') {
                    continue;
                }
                if let Some(after_dash) = bt.strip_prefix("- ") {
                    items.push(parse_scalar(after_dash.trim())?);
                } else if bt == "-" {
                    items.push(String::new());
                } else {
                    all_list = false;
                    break;
                }
            }
            if all_list {
                entries.push((key.to_owned(), YamlValue::List(items)));
            } else {
                let mut raw = format!("{key}:");
                for bl in &block_lines {
                    raw.push('\n');
                    raw.push_str(bl);
                }
                entries.push((key.to_owned(), YamlValue::RawBlock(raw)));
            }
        } else if !block_lines.is_empty() {
            // Multi-line block scalar (`|`, `>`, or nested value) -> preserve verbatim.
            let mut raw = line.to_owned();
            for bl in &block_lines {
                raw.push('\n');
                raw.push_str(bl);
            }
            entries.push((key.to_owned(), YamlValue::RawBlock(raw)));
        } else if rest.starts_with('[') {
            let list = parse_inline_list(rest)?;
            entries.push((key.to_owned(), YamlValue::List(list)));
        } else {
            let scalar = parse_scalar(rest)?;
            entries.push((key.to_owned(), YamlValue::Scalar(scalar)));
        }
        i = j;
    }
    Ok(entries)
}

fn parse_inline_list(raw: &str) -> std::result::Result<Vec<String>, &'static str> {
    let inner = raw
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .ok_or("unclosed_list")?
        .trim();
    if inner.is_empty() {
        return Ok(Vec::new());
    }
    let mut items = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for ch in inner.chars() {
        if escaped {
            cur.push(ch);
            escaped = false;
            continue;
        }
        if in_double && ch == '\\' {
            cur.push(ch);
            escaped = true;
            continue;
        }
        if !in_single && ch == '"' {
            in_double = !in_double;
            cur.push(ch);
            continue;
        }
        if !in_double && ch == '\'' {
            in_single = !in_single;
            cur.push(ch);
            continue;
        }
        if !in_single && !in_double && ch == ',' {
            items.push(parse_scalar(cur.trim())?);
            cur.clear();
            continue;
        }
        cur.push(ch);
    }
    if in_single || in_double {
        return Err("unclosed_quote");
    }
    if !cur.trim().is_empty() {
        items.push(parse_scalar(cur.trim())?);
    }
    Ok(items)
}

fn parse_scalar(raw: &str) -> std::result::Result<String, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "null" || trimmed == "~" {
        return Ok(String::new());
    }
    if let Some(inner) = trimmed.strip_prefix('"') {
        let Some(inner) = inner.strip_suffix('"') else {
            return Err("unclosed_double_quote");
        };
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some('/') => out.push('/'),
                    Some('u') => {
                        let hex_str: String = chars.by_ref().take(4).collect();
                        if hex_str.len() != 4 {
                            return Err("bad_unicode_escape");
                        }
                        let code =
                            u32::from_str_radix(&hex_str, 16).map_err(|_| "bad_unicode_escape")?;
                        let c = char::from_u32(code).ok_or("bad_unicode_escape")?;
                        out.push(c);
                    }
                    Some(other) => out.push(other),
                    None => return Err("dangling_escape"),
                }
            } else {
                out.push(ch);
            }
        }
        return Ok(out);
    }
    if let Some(inner) = trimmed.strip_prefix('\'') {
        let Some(inner) = inner.strip_suffix('\'') else {
            return Err("unclosed_single_quote");
        };
        return Ok(inner.replace("''", "'"));
    }
    // Plain unquoted scalar: strip trailing `# comment` preceded by whitespace.
    let mut plain = trimmed;
    if let Some(idx) = trimmed.find(" #") {
        plain = trimmed[..idx].trim_end();
    }
    Ok(plain.to_owned())
}

/// Format a YAML scalar cleanly and deterministically.
pub fn format_yaml_scalar(value: &str) -> String {
    let needs_quotes = value.is_empty()
        || value.starts_with([
            ' ', '\t', '-', '?', ':', '#', '&', '*', '!', '|', '>', '\'', '"', '%', '@', '`', '[',
            ']', '{', '}', ',',
        ])
        || value.ends_with([' ', '\t', ':'])
        || value.contains(['\n', '\r', '\t', '"', '\'', '#', ':'])
        || matches!(
            value.to_ascii_lowercase().as_str(),
            "true" | "false" | "null" | "~" | "yes" | "no" | "on" | "off"
        )
        || value.parse::<f64>().is_ok();
    if !needs_quotes {
        return value.to_owned();
    }
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Sanitize a wiki page summary to a single line of at most `MAX_SUMMARY_CHARS` Unicode chars.
pub fn sanitize_summary(raw: &str) -> String {
    let collapsed: String = normalize_nfc(raw)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let mut out = String::new();
    for (idx, ch) in collapsed.chars().enumerate() {
        if idx >= MAX_SUMMARY_CHARS {
            break;
        }
        out.push(ch);
    }
    out.trim().to_owned()
}

/// Derive a deterministic 1-line fallback summary from Markdown body (first non-heading line).
pub fn fallback_summary_from_body(body: &str) -> String {
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('#')
            || trimmed.starts_with("```")
            || trimmed.starts_with("---")
            || trimmed.starts_with("<!--")
        {
            continue;
        }
        let cleaned = trimmed
            .trim_start_matches([
                '-', '*', '>', ' ', '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', '.',
            ])
            .trim();
        if !cleaned.is_empty() {
            return sanitize_summary(cleaned);
        }
    }
    String::new()
}

/// Extract display title fallback from first `# H1` or filename stem.
pub fn fallback_title_from_body_or_path(rel_path: &str, body: &str) -> String {
    for line in body.lines() {
        let trimmed = line.trim();
        if let Some(h1) = trimmed.strip_prefix("# ") {
            let title = h1.trim();
            if !title.is_empty() {
                return normalize_nfc(title);
            }
        }
        if !trimmed.is_empty() {
            break;
        }
    }
    let stem = rel_path
        .rsplit('/')
        .next()
        .unwrap_or(rel_path)
        .strip_suffix(".md")
        .or_else(|| {
            rel_path
                .rsplit('/')
                .next()
                .and_then(|s| s.strip_suffix(".txt"))
        })
        .unwrap_or(rel_path);
    normalize_nfc(stem)
}

/// Normalize a `sources:` entry from frontmatter (accepting vault-relative `raw/...`,
/// relative `../raw/...`, or bare `raw_id`) into canonical `raw/YYYY-MM/<raw_id>.md`.
pub fn normalize_source_ref(wiki_rel_path: &str, raw_ref: &str) -> Option<String> {
    let trimmed = raw_ref.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("raw/") {
        return normalize_rel_path(trimmed).ok();
    }
    if layout::is_valid_raw_id(trimmed) {
        return layout::raw_rel_path_from_id(trimmed).ok();
    }
    let resolved = layout::resolve_markdown_link(wiki_rel_path, trimmed)?;
    if resolved.starts_with("raw/") {
        Some(resolved)
    } else {
        None
    }
}

/// Parsed representation of a `wiki/*.md` file on disk.
#[derive(Debug, Clone)]
pub struct ParsedWikiDoc {
    pub frontmatter: WikiFrontmatter,
    pub body: String,
    pub has_frontmatter: bool,
    pub frontmatter_error: bool,
    /// Relative links found inside Markdown body pointing to `wiki/...` pages.
    pub wiki_links: Vec<String>,
    /// Union of frontmatter `sources:` and inline Markdown body links pointing to `raw/...`.
    pub all_raw_sources: Vec<String>,
}

/// Parse a `wiki/*.md` document gracefully (never fails on malformed external YAML).
pub fn parse_wiki_doc(rel_path: &str, content: &str, fallback_updated_at: &str) -> ParsedWikiDoc {
    let split = split_frontmatter(content);
    let surrogate_id = format!(
        "ext:{}",
        &sha256_hex(crate::fs_util::norm_path_key(rel_path).as_bytes())[..12]
    );
    let mut id: Option<String> = None;
    let mut title: Option<String> = None;
    let mut summary: Option<String> = None;
    let mut collections: Vec<String> = Vec::new();
    let mut legacy_category: Option<String> = None;
    let mut pinned = false;
    let mut has_imported = false;
    let mut sources: Vec<String> = Vec::new();
    let mut updated_at: Option<String> = None;
    let mut created_at: Option<String> = None;
    let mut extra: Vec<(String, String)> = Vec::new();
    let mut frontmatter_error = false;
    let mut body = split.body.to_owned();

    if let Some(yaml) = split.yaml {
        match parse_yaml_entries(yaml) {
            Ok(entries) => {
                for (key, value) in entries {
                    match (key.as_str(), value) {
                        ("id", YamlValue::Scalar(v)) if !v.is_empty() => id = Some(v),
                        ("title", YamlValue::Scalar(v)) if !v.is_empty() => {
                            title = Some(normalize_nfc(&v))
                        }
                        ("summary", YamlValue::Scalar(v)) => summary = Some(sanitize_summary(&v)),
                        ("collections", YamlValue::List(list)) => {
                            collections = list
                                .into_iter()
                                .map(|s| normalize_nfc(s.trim()))
                                .filter(|s| !s.is_empty())
                                .collect();
                        }
                        ("collections", YamlValue::Scalar(v)) if !v.is_empty() => {
                            collections = vec![normalize_nfc(v.trim())];
                        }
                        ("category", YamlValue::Scalar(v)) if !v.is_empty() => {
                            legacy_category = Some(normalize_nfc(v.trim()));
                        }
                        ("pinned", YamlValue::Scalar(v)) => {
                            pinned =
                                matches!(v.to_ascii_lowercase().as_str(), "true" | "1" | "yes");
                        }
                        ("has_imported", YamlValue::Scalar(v)) => {
                            has_imported =
                                matches!(v.to_ascii_lowercase().as_str(), "true" | "1" | "yes");
                        }
                        ("sources", YamlValue::List(list)) => {
                            for item in list {
                                if let Some(norm) = normalize_source_ref(rel_path, &item)
                                    && !sources.contains(&norm)
                                {
                                    sources.push(norm);
                                }
                            }
                        }
                        ("sources", YamlValue::Scalar(v)) if !v.is_empty() => {
                            if let Some(norm) = normalize_source_ref(rel_path, &v)
                                && !sources.contains(&norm)
                            {
                                sources.push(norm);
                            }
                        }
                        ("updated_at", YamlValue::Scalar(v)) if !v.is_empty() => {
                            updated_at = Some(v)
                        }
                        ("created_at", YamlValue::Scalar(v)) if !v.is_empty() => {
                            created_at = Some(v)
                        }
                        // Preserve any unknown Obsidian/user keys verbatim.
                        (other, YamlValue::Scalar(v)) => {
                            extra.push((
                                other.to_owned(),
                                format!("{other}: {}", format_yaml_scalar(&v)),
                            ));
                        }
                        (other, YamlValue::List(list)) => {
                            if list.is_empty() {
                                extra.push((other.to_owned(), format!("{other}: []")));
                            } else {
                                let mut raw = format!("{other}:");
                                for item in list {
                                    raw.push_str("\n  - ");
                                    raw.push_str(&format_yaml_scalar(&item));
                                }
                                extra.push((other.to_owned(), raw));
                            }
                        }
                        (other, YamlValue::RawBlock(raw)) => {
                            extra.push((other.to_owned(), raw));
                        }
                    }
                }
            }
            Err(_) => {
                // Malformed YAML: never lose or hide user content.
                frontmatter_error = true;
                body = content
                    .strip_prefix('\u{feff}')
                    .unwrap_or(content)
                    .to_owned();
            }
        }
    }

    if collections.is_empty()
        && let Some(cat) = legacy_category
    {
        collections.push(cat);
    }
    collections.sort();
    collections.dedup();

    let (wiki_links, body_raw_links) = extract_markdown_links(rel_path, &body);
    let mut all_raw_sources = sources.clone();
    for raw_link in body_raw_links {
        if !all_raw_sources.contains(&raw_link) {
            all_raw_sources.push(raw_link);
        }
    }
    all_raw_sources.sort();
    all_raw_sources.dedup();

    let resolved_title = title.unwrap_or_else(|| fallback_title_from_body_or_path(rel_path, &body));
    let resolved_summary = summary
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback_summary_from_body(&body));

    ParsedWikiDoc {
        frontmatter: WikiFrontmatter {
            id: id.unwrap_or(surrogate_id),
            title: resolved_title,
            summary: resolved_summary,
            collections,
            pinned,
            has_imported,
            sources,
            updated_at: updated_at.unwrap_or_else(|| fallback_updated_at.to_owned()),
            created_at,
            extra,
        },
        body,
        has_frontmatter: split.yaml.is_some() && !frontmatter_error,
        frontmatter_error,
        wiki_links,
        all_raw_sources,
    }
}

/// Serialize a `wiki/*.md` document deterministically, preserving unknown frontmatter keys.
pub fn serialize_wiki_doc(fm: &WikiFrontmatter, body: &str) -> String {
    let mut out = String::new();
    out.push_str("---\n");
    out.push_str(&format!("id: {}\n", format_yaml_scalar(&fm.id)));
    out.push_str(&format!(
        "title: {}\n",
        format_yaml_scalar(&normalize_nfc(&fm.title))
    ));
    out.push_str(&format!(
        "summary: {}\n",
        format_yaml_scalar(&sanitize_summary(&fm.summary))
    ));
    if fm.collections.is_empty() {
        out.push_str("collections: []\n");
    } else {
        out.push_str("collections:\n");
        for col in &fm.collections {
            out.push_str(&format!("  - {}\n", format_yaml_scalar(col)));
        }
    }
    out.push_str(&format!("pinned: {}\n", fm.pinned));
    out.push_str(&format!("has_imported: {}\n", fm.has_imported));
    if fm.sources.is_empty() {
        out.push_str("sources: []\n");
    } else {
        out.push_str("sources:\n");
        for src in &fm.sources {
            out.push_str(&format!("  - {}\n", format_yaml_scalar(src)));
        }
    }
    if let Some(created) = &fm.created_at
        && !created.is_empty()
    {
        out.push_str(&format!("created_at: {}\n", format_yaml_scalar(created)));
    }
    out.push_str(&format!(
        "updated_at: {}\n",
        format_yaml_scalar(&fm.updated_at)
    ));
    for (_, raw_line) in &fm.extra {
        out.push_str(raw_line.trim_end());
        out.push('\n');
    }
    out.push_str("---\n\n");
    let body_trimmed = body.trim_start_matches(['\r', '\n']);
    out.push_str(body_trimmed);
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// Parsed representation of a `raw/YYYY-MM/<raw_id>.md` file on disk.
#[derive(Debug, Clone)]
pub struct ParsedRawDoc {
    pub frontmatter: RawFrontmatter,
    pub body: String,
    pub frontmatter_error: bool,
}

/// Parse a `raw/` file gracefully (supports plain Finder-dropped `.md`/`.txt` files with no YAML).
pub fn parse_raw_doc(rel_path: &str, content: &str, fallback_created_at: &str) -> ParsedRawDoc {
    let split = split_frontmatter(content);
    let fallback_id = layout::raw_id_from_rel_path(rel_path).unwrap_or_else(|| {
        format!(
            "raw-{}",
            &sha256_hex(crate::fs_util::norm_path_key(rel_path).as_bytes())[..12]
        )
    });
    let mut id: Option<String> = None;
    let mut request_id: Option<String> = None;
    let mut created_at: Option<String> = None;
    let mut origin: Option<RawOrigin> = None;
    let mut source_app: Option<String> = None;
    let mut authorship: Option<Authorship> = None;
    let mut project: Option<String> = None;
    let mut session_uri: Option<String> = None;
    let mut file_name: Option<String> = None;
    let mut title: Option<String> = None;
    let mut context: Option<String> = None;
    let mut extra: Vec<(String, String)> = Vec::new();
    let mut frontmatter_error = false;
    let mut body = split.body.to_owned();

    if let Some(yaml) = split.yaml {
        match parse_yaml_entries(yaml) {
            Ok(entries) => {
                for (key, value) in entries {
                    match (key.as_str(), value) {
                        ("id", YamlValue::Scalar(v)) if !v.is_empty() => id = Some(v),
                        ("request_id", YamlValue::Scalar(v)) if !v.is_empty() => {
                            request_id = Some(v)
                        }
                        ("created_at", YamlValue::Scalar(v)) if !v.is_empty() => {
                            created_at = Some(v)
                        }
                        ("origin", YamlValue::Scalar(v)) => origin = RawOrigin::parse(&v),
                        ("source_app", YamlValue::Scalar(v)) if !v.is_empty() => {
                            source_app = Some(v)
                        }
                        ("authorship", YamlValue::Scalar(v)) => authorship = Authorship::parse(&v),
                        ("project", YamlValue::Scalar(v)) if !v.is_empty() => project = Some(v),
                        ("session_uri", YamlValue::Scalar(v)) if !v.is_empty() => {
                            session_uri = Some(v)
                        }
                        ("file_name", YamlValue::Scalar(v)) if !v.is_empty() => file_name = Some(v),
                        ("title", YamlValue::Scalar(v)) if !v.is_empty() => title = Some(v),
                        ("context", YamlValue::Scalar(v)) if !v.is_empty() => context = Some(v),
                        (other, YamlValue::Scalar(v)) => {
                            extra.push((
                                other.to_owned(),
                                format!("{other}: {}", format_yaml_scalar(&v)),
                            ));
                        }
                        (other, YamlValue::List(list)) => {
                            let mut raw = format!("{other}:");
                            for item in list {
                                raw.push_str("\n  - ");
                                raw.push_str(&format_yaml_scalar(&item));
                            }
                            extra.push((other.to_owned(), raw));
                        }
                        (other, YamlValue::RawBlock(raw)) => extra.push((other.to_owned(), raw)),
                    }
                }
            }
            Err(_) => {
                frontmatter_error = true;
                body = content
                    .strip_prefix('\u{feff}')
                    .unwrap_or(content)
                    .to_owned();
            }
        }
    }

    let resolved_origin = origin.unwrap_or_else(|| {
        if split.yaml.is_none() {
            RawOrigin::Imported
        } else {
            RawOrigin::User
        }
    });
    let resolved_authorship = authorship.unwrap_or(match resolved_origin {
        RawOrigin::Imported => Authorship::ImportedUnknown,
        _ => Authorship::User,
    });
    let resolved_file_name = file_name.or_else(|| {
        if split.yaml.is_none() {
            rel_path.rsplit('/').next().map(str::to_owned)
        } else {
            None
        }
    });

    ParsedRawDoc {
        frontmatter: RawFrontmatter {
            id: id.unwrap_or(fallback_id),
            request_id,
            created_at: created_at.unwrap_or_else(|| fallback_created_at.to_owned()),
            origin: resolved_origin,
            source_app: source_app.unwrap_or_else(|| {
                if split.yaml.is_none() {
                    "Finder".into()
                } else {
                    "Memivy".into()
                }
            }),
            authorship: resolved_authorship,
            project,
            session_uri,
            file_name: resolved_file_name,
            title,
            context,
            extra,
        },
        body,
        frontmatter_error,
    }
}

/// Serialize a write-once `raw/` Markdown document deterministically.
pub fn serialize_raw_doc(fm: &RawFrontmatter, body: &str) -> String {
    let mut out = String::new();
    out.push_str("---\n");
    out.push_str(&format!("id: {}\n", format_yaml_scalar(&fm.id)));
    if let Some(req) = &fm.request_id
        && !req.is_empty()
    {
        out.push_str(&format!("request_id: {}\n", format_yaml_scalar(req)));
    }
    out.push_str(&format!(
        "created_at: {}\n",
        format_yaml_scalar(&fm.created_at)
    ));
    out.push_str(&format!("origin: {}\n", fm.origin.as_str()));
    out.push_str(&format!(
        "source_app: {}\n",
        format_yaml_scalar(&fm.source_app)
    ));
    out.push_str(&format!("authorship: {}\n", fm.authorship.as_str()));
    if let Some(project) = &fm.project
        && !project.is_empty()
    {
        out.push_str(&format!("project: {}\n", format_yaml_scalar(project)));
    }
    if let Some(uri) = &fm.session_uri
        && !uri.is_empty()
    {
        out.push_str(&format!("session_uri: {}\n", format_yaml_scalar(uri)));
    }
    if let Some(file_name) = &fm.file_name
        && !file_name.is_empty()
    {
        out.push_str(&format!("file_name: {}\n", format_yaml_scalar(file_name)));
    }
    if let Some(title) = &fm.title
        && !title.is_empty()
    {
        out.push_str(&format!("title: {}\n", format_yaml_scalar(title)));
    }
    if let Some(context) = &fm.context
        && !context.is_empty()
    {
        out.push_str(&format!("context: {}\n", format_yaml_scalar(context)));
    }
    for (_, raw_line) in &fm.extra {
        out.push_str(raw_line.trim_end());
        out.push('\n');
    }
    out.push_str("---\n\n");
    out.push_str(body);
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// Extract vault-bounded `wiki/` and `raw/` links from Markdown body via `pulldown-cmark`.
pub fn extract_markdown_links(from_rel_path: &str, body: &str) -> (Vec<String>, Vec<String>) {
    let mut wiki_links = Vec::new();
    let mut raw_links = Vec::new();
    let parser = Parser::new(body);
    for event in parser {
        if let Event::Start(Tag::Link { dest_url, .. }) = event
            && let Some(resolved) = layout::resolve_markdown_link(from_rel_path, &dest_url)
        {
            if resolved.starts_with("wiki/")
                && !resolved.starts_with("wiki/_index/")
                && resolved != from_rel_path
            {
                wiki_links.push(resolved);
            } else if resolved.starts_with("raw/") {
                raw_links.push(resolved);
            }
        }
    }
    wiki_links.sort();
    wiki_links.dedup();
    raw_links.sort();
    raw_links.dedup();
    (wiki_links, raw_links)
}
