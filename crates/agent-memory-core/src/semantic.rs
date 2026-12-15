//! Semantic duplicate candidates: pairs of indexed units whose stored embeddings are alike.
//!
//! The units are whole functions and methods of production code (the graph's symbol chunks
//! of at least [`CODE_MIN_LINES`] lines) or documentation sections and agent notes of at
//! least [`DOCS_MIN_BYTES`] bytes. Every unit is compared with every other one by the
//! cosine of its stored compact vector (an exact brute force, no approximate index); a
//! pair is a candidate when it is among the [`TOP_K`] nearest units of one of its ends and
//! at least [`THRESHOLD`] alike. Pairs inside one file, pairs whose texts are equal after
//! whitespace is collapsed (the exact duplicate report has them) and units of template
//! machinery (`xtask/`, `scaffold/`, `components/ui/`, repositories named `*-template`,
//! intentional forks) are left out.
//!
//! The 2026-12 prototype measured precision flat at about 31% over similarities 0.91-0.95
//! in the duplicate review rubric, so the threshold only bounds the
//! candidate set; a model judges the pairs.

use std::{
    collections::{BTreeSet, HashMap, hash_map::DefaultHasher},
    hash::Hasher,
};

use anyhow::{Context, Result, ensure};
use rayon::prelude::*;
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::packed;

/// Cosine a candidate pair must reach: where the prototype's similarity curve falls
/// steeply (2,768 pairs at 0.80, 903 at 0.85, 212 at 0.90 over 7,231 functions).
pub const THRESHOLD: f32 = 0.85;
/// Nearest units kept per unit.
pub const TOP_K: usize = 5;
/// Smallest compared function, in source lines.
pub const CODE_MIN_LINES: i64 = 8;
/// Smallest compared documentation chunk, in bytes.
pub const DOCS_MIN_BYTES: i64 = 300;
/// Largest number of pairs one call returns.
pub const MAX_PAIRS: usize = 1000;

/// What is compared.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Corpus {
    /// Whole functions and methods of production code.
    #[default]
    Code,
    /// Documentation sections and agent notes.
    Docs,
}

impl Corpus {
    /// The name on the socket and in stored results.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Code => "code",
            Self::Docs => "docs",
        }
    }
}

/// One end of a candidate pair.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Side {
    /// `repo@rev:path:A-B` of a function or document chunk, `note-N` of a note and
    /// `note-N#slug` of a section of a note document.
    pub reference: String,
    /// Repository, absent for notes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// Repository-relative path, absent for notes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Function or method name for code; the chunk title for documents and notes.
    pub name: String,
    /// Source lines of the unit.
    pub lines: usize,
}

/// One candidate pair, `a` before `b` by reference.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pair {
    /// Cosine of the two stored vectors, rounded to three decimals.
    pub similarity: f64,
    /// The two ends are in different repositories.
    pub cross_repo: bool,
    /// First end.
    pub a: Side,
    /// Second end.
    pub b: Side,
}

/// The candidates of one corpus.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Candidates {
    /// What was compared.
    pub corpus: Corpus,
    /// Embedding model of the compared vectors.
    pub model: String,
    /// Cosine a pair had to reach.
    pub threshold: f64,
    /// Nearest units kept per unit.
    pub top_k: usize,
    /// Units compared after the filters.
    pub units: usize,
    /// Candidate pairs before the limit.
    pub found: usize,
    /// The most similar pairs, most similar first.
    pub pairs: Vec<Pair>,
}

/// One compared unit with its vector.
struct Unit {
    side: Side,
    /// Same-file key: repository and path, or the note reference without its section.
    file: (Option<String>, String),
    /// Hash of the text with whitespace collapsed.
    text: u64,
    scale: f32,
    values: Vec<i8>,
}

/// Path components of tests, vendored and generated code.
const SKIP_DIRS: &[&str] = &[
    "tests",
    "test",
    "__tests__",
    "vendor",
    "node_modules",
    "third_party",
    "third-party",
    "fixtures",
    "testdata",
    "dist",
];

/// Template machinery whose forks are intentional.
fn template(repo: Option<&str>, path: &str) -> bool {
    repo.is_some_and(|repo| repo.ends_with("-template"))
        || path
            .split('/')
            .any(|part| part == "xtask" || part == "scaffold")
        || path.contains("components/ui/")
}

/// Test-only files indexed as production code.
fn test_file(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    name == "tests.rs"
        || name.ends_with("_tests.rs")
        || name.ends_with("_test.rs")
        || name.ends_with("_test.go")
        || (name.starts_with("test_") && name.ends_with(".py"))
        || name.contains(".test.")
        || name.contains(".spec.")
}

fn skipped(path: &str) -> bool {
    path.split('/').any(|part| SKIP_DIRS.contains(&part)) || test_file(path)
}

/// Hash of the text with every whitespace run collapsed.
fn text_hash(body: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    for word in body.split_whitespace() {
        hasher.write(word.as_bytes());
        hasher.write_u8(b' ');
    }
    hasher.finish()
}

/// The embedding model with the most stored vectors, if any.
fn model(conn: &Connection) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT model_id FROM embeddings GROUP BY model_id ORDER BY count(*) DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()?)
}

/// The units of `corpus` with their vectors.
fn units(conn: &Connection, corpus: Corpus, model: &str) -> Result<Vec<Unit>> {
    let filter = match corpus {
        Corpus::Code => {
            "c.source='code' AND c.role='production' AND c.file_kind='code'
             AND (c.title LIKE '% (function)' OR c.title LIKE '% (method)')
             AND c.last_line - c.first_line + 1 >= ?2"
        }
        Corpus::Docs => "c.source IN ('doc','note') AND length(c.body) >= ?2",
    };
    let floor = match corpus {
        Corpus::Code => CODE_MIN_LINES,
        Corpus::Docs => DOCS_MIN_BYTES,
    };
    let mut select = conn.prepare(&format!(
        "SELECT c.ref, c.repo, c.path, c.title, c.first_line, c.last_line, c.body,
                e.dimensions, e.vector
         FROM chunks c JOIN embeddings e ON e.chunk_id=c.id AND e.model_id=?1
         WHERE {filter} ORDER BY c.id"
    ))?;
    let mut rows = select.query(rusqlite::params![model, floor])?;
    let mut units = Vec::new();
    // Another indexed revision of one function repeats it: the first one is kept.
    let mut seen = BTreeSet::new();
    while let Some(row) = rows.next()? {
        let reference: String = row.get(0)?;
        let repo: Option<String> = row.get(1)?;
        let path: Option<String> = row.get(2)?;
        let title: String = row.get(3)?;
        let (first, last): (i64, i64) = (row.get(4)?, row.get(5)?);
        let body: String = row.get(6)?;
        let dimensions = usize::try_from(row.get::<_, i64>(7)?)?;
        let blob: Vec<u8> = row.get(8)?;
        let name = match corpus {
            Corpus::Code => {
                let Some(path) = path.as_deref() else {
                    continue;
                };
                if skipped(path) || template(repo.as_deref(), path) {
                    continue;
                }
                // `<repo> <path> <name> (<kind>)`.
                let rest = title
                    .strip_prefix(&format!("{} {path} ", repo.as_deref().unwrap_or("")))
                    .unwrap_or(&title);
                rest.rsplit_once(" (")
                    .map_or(rest, |(name, _)| name)
                    .to_owned()
            }
            Corpus::Docs => {
                if path.as_deref().is_some_and(|path| {
                    skipped(path)
                        || path
                            .rsplit('/')
                            .next()
                            .is_some_and(|name| name.to_ascii_lowercase().starts_with("changelog"))
                }) {
                    continue;
                }
                title.clone()
            }
        };
        // The sections of one document (`note-N#slug`, `note-N#slug/2`) and its note chunk
        // share a file: a document is not its own duplicate.
        let file = match &path {
            Some(path) => (repo.clone(), path.clone()),
            None => (
                None,
                reference
                    .split_once('#')
                    .map_or(reference.as_str(), |(note, _)| note)
                    .to_owned(),
            ),
        };
        if !seen.insert((file.clone(), name.clone(), body.len())) {
            continue;
        }
        let Ok((scale, coordinates)) = packed::layout(&blob, dimensions) else {
            // Legacy full-precision rows are not compared.
            continue;
        };
        units.push(Unit {
            side: Side {
                reference,
                repo,
                path,
                name,
                lines: usize::try_from(last - first + 1).unwrap_or(0),
            },
            file,
            text: text_hash(&body),
            scale,
            values: coordinates.iter().map(|&byte| byte as i8).collect(),
        });
    }
    Ok(units)
}

/// The candidate pairs of `corpus`, most similar first, at most `limit` of them.
pub fn candidates(conn: &Connection, corpus: Corpus, limit: usize) -> Result<Candidates> {
    ensure!(
        (1..=MAX_PAIRS).contains(&limit),
        "limit must be between 1 and {MAX_PAIRS}"
    );
    let Some(model) = model(conn)? else {
        return Ok(Candidates {
            corpus,
            model: String::new(),
            threshold: f64::from(THRESHOLD),
            top_k: TOP_K,
            units: 0,
            found: 0,
            pairs: Vec::new(),
        });
    };
    let units = units(conn, corpus, &model)?;
    // Each unit's nearest neighbours in other files, in parallel; every pair once.
    let edges: Vec<(usize, usize, f32)> = (0..units.len())
        .into_par_iter()
        .flat_map_iter(|i| {
            let unit = &units[i];
            let mut best: Vec<(f32, usize)> = Vec::with_capacity(TOP_K + 1);
            for (j, other) in units.iter().enumerate() {
                if i == j || unit.file == other.file || unit.text == other.text {
                    continue;
                }
                let similarity =
                    packed::dot(&unit.values, &other.values) as f32 * unit.scale * other.scale;
                if similarity < THRESHOLD
                    || (best.len() == TOP_K && best.last().is_some_and(|(s, _)| *s >= similarity))
                {
                    continue;
                }
                let at = best.partition_point(|(s, _)| *s >= similarity);
                best.insert(at, (similarity, j));
                best.truncate(TOP_K);
            }
            best.into_iter()
                .map(move |(similarity, j)| (i.min(j), i.max(j), similarity))
        })
        .collect();
    // Drop vectors and comparison metadata before building and ranking the unique pairs.
    let sides: Vec<Side> = units.into_iter().map(|unit| unit.side).collect();
    let mut unique: HashMap<(usize, usize), f32> = HashMap::new();
    for (i, j, similarity) in edges {
        unique.insert((i, j), similarity);
    }
    // Rank compact edges by the same rounded score and ordered references as the output.
    let mut ranked: Vec<_> = unique
        .into_iter()
        .map(|((mut a, mut b), similarity)| {
            if sides[b].reference < sides[a].reference {
                std::mem::swap(&mut a, &mut b);
            }
            ((f64::from(similarity) * 1000.0).round() / 1000.0, a, b)
        })
        .collect();
    ranked.sort_by(|&(x, xa, xb), &(y, ya, yb)| {
        y.partial_cmp(&x)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| sides[xa].reference.cmp(&sides[ya].reference))
            .then_with(|| sides[xb].reference.cmp(&sides[yb].reference))
    });
    let found = ranked.len();
    let pairs = ranked
        .into_iter()
        .take(limit)
        .map(|(similarity, a, b)| Pair {
            similarity,
            cross_repo: sides[a].repo != sides[b].repo,
            a: sides[a].clone(),
            b: sides[b].clone(),
        })
        .collect();
    Ok(Candidates {
        corpus,
        model,
        threshold: (f64::from(THRESHOLD) * 100.0).round() / 100.0,
        top_k: TOP_K,
        units: sides.len(),
        found,
        pairs,
    })
}

/// The indexed text of one unit, for a judge's prompt.
pub fn text(conn: &Connection, reference: &str) -> Result<String> {
    conn.query_row("SELECT body FROM chunks WHERE ref=?1", [reference], |row| {
        row.get(0)
    })
    .optional()?
    .context("unit is no longer indexed")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{packed::Quantized, store};

    /// Insert one chunk with a vector pointing along `direction` (unit length).
    fn add(
        conn: &Connection,
        (reference, source, role, kind): (&str, &str, &str, Option<&str>),
        (repo, path, title, lines): (Option<&str>, Option<&str>, &str, i64),
        body: &str,
        direction: &[f32],
    ) -> Result<()> {
        conn.execute(
            "INSERT INTO chunks(ref,source,file_kind,role,repo,rev,path,first_line,last_line,title,body)
             VALUES(?1,?2,?3,?4,?5,'HEAD',?6,1,?7,?8,?9)",
            rusqlite::params![reference, source, kind, role, repo, path, lines, title, body],
        )?;
        let id = conn.last_insert_rowid();
        let mut values = vec![0.0_f32; 8];
        values[..direction.len()].copy_from_slice(direction);
        let norm = values.iter().map(|v| v * v).sum::<f32>().sqrt();
        values.iter_mut().for_each(|v| *v /= norm);
        let vector = Quantized::new(&values)?.encode();
        conn.execute(
            "INSERT INTO embeddings(chunk_id,model_id,dimensions,vector) VALUES(?1,'m',8,?2)",
            rusqlite::params![id, vector],
        )?;
        Ok(())
    }

    fn function(
        conn: &Connection,
        repo: &str,
        path: &str,
        name: &str,
        body: &str,
        direction: &[f32],
    ) -> Result<()> {
        add(
            conn,
            (
                &format!("{repo}@HEAD:{path}:1-12#{name}"),
                "code",
                "production",
                Some("code"),
            ),
            (
                Some(repo),
                Some(path),
                &format!("{repo} {path} {name} (function)"),
                12,
            ),
            body,
            direction,
        )
    }

    /// Cross-file pairs above the threshold are found, most similar first; same-file,
    /// equal-text, template, test, short and unrelated units are not.
    #[test]
    fn code_candidates_follow_the_filters() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut conn = store::writable(&temp.path().join("index.sqlite"))?;
        store::rebuild(&mut conn)?.commit()?;
        function(
            &conn,
            "alpha",
            "src/a.rs",
            "walk",
            "fn walk() { one }",
            &[1.0, 0.1],
        )?;
        function(
            &conn,
            "beta",
            "src/b.rs",
            "visit",
            "fn visit() { two }",
            &[1.0, 0.15],
        )?;
        // Same file as `walk`: not a pair with it.
        function(
            &conn,
            "alpha",
            "src/a.rs",
            "walk_again",
            "fn walk_again() { three }",
            &[1.0, 0.12],
        )?;
        // Equal text after whitespace: the exact report has it.
        function(
            &conn,
            "gamma",
            "src/c.rs",
            "walk",
            "fn  walk()\n{ one }",
            &[1.0, 0.1],
        )?;
        // Template machinery and test files.
        function(
            &conn,
            "alpha",
            "xtask/src/main.rs",
            "walker",
            "fn walker() { four }",
            &[1.0, 0.1],
        )?;
        function(
            &conn,
            "alpha-template",
            "src/a.rs",
            "walker",
            "fn walker() { five }",
            &[1.0, 0.1],
        )?;
        function(
            &conn,
            "alpha",
            "src/a_tests.rs",
            "walker",
            "fn walker() { six }",
            &[1.0, 0.1],
        )?;
        // Unrelated direction.
        function(
            &conn,
            "beta",
            "src/d.rs",
            "parse",
            "fn parse() { seven }",
            &[0.0, 0.0, 1.0],
        )?;
        let found = candidates(&conn, Corpus::Code, 10)?;
        assert_eq!(found.units, 5, "{found:?}");
        let names: Vec<(String, String)> = found
            .pairs
            .iter()
            .map(|pair| {
                let end =
                    |side: &Side| format!("{}:{}", side.repo.as_deref().unwrap_or(""), side.name);
                (end(&pair.a), end(&pair.b))
            })
            .collect();
        assert!(
            names.contains(&("alpha:walk".into(), "beta:visit".into())),
            "{names:?}"
        );
        for (a, b) in &names {
            assert!(
                !(a.starts_with("alpha:walk") && b.starts_with("alpha:walk")),
                "same file: {names:?}"
            );
            assert!(
                !a.ends_with(":parse") && !b.ends_with(":parse"),
                "{names:?}"
            );
            assert!(
                !(a == "alpha:walk" && b == "gamma:walk"),
                "equal text: {names:?}"
            );
        }
        assert!(
            found
                .pairs
                .windows(2)
                .all(|w| w[0].similarity >= w[1].similarity)
        );
        assert!(found.pairs.iter().all(|pair| pair.similarity >= 0.85));
        assert!(found.pairs[0].cross_repo || found.pairs[0].a.repo == found.pairs[0].b.repo);
        assert_eq!(candidates(&conn, Corpus::Code, 1)?.pairs.len(), 1);
        assert!(candidates(&conn, Corpus::Code, 0).is_err());
        Ok(())
    }

    /// Documents and notes are compared with each other; changelogs and short chunks are not.
    #[test]
    fn docs_candidates_include_notes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut conn = store::writable(&temp.path().join("index.sqlite"))?;
        store::rebuild(&mut conn)?.commit()?;
        let long = |word: &str| format!("{word} ").repeat(80);
        add(
            &conn,
            ("alpha@HEAD:README.md:1-12", "doc", "doc", Some("doc")),
            (
                Some("alpha"),
                Some("README.md"),
                "alpha README.md — Refresh",
                12,
            ),
            &long("refresh"),
            &[1.0, 0.1],
        )?;
        add(
            &conn,
            ("note-7", "note", "note", None),
            (None, None, "[howto] Refresh the index", 5),
            &long("index"),
            &[1.0, 0.12],
        )?;
        add(
            &conn,
            ("alpha@HEAD:CHANGELOG.md:1-12", "doc", "doc", Some("doc")),
            (
                Some("alpha"),
                Some("CHANGELOG.md"),
                "alpha CHANGELOG.md — 0.1",
                12,
            ),
            &long("change"),
            &[1.0, 0.1],
        )?;
        add(
            &conn,
            ("beta@HEAD:short.md:1-2", "doc", "doc", Some("doc")),
            (Some("beta"), Some("short.md"), "beta short.md", 2),
            "short",
            &[1.0, 0.1],
        )?;
        let found = candidates(&conn, Corpus::Docs, 10)?;
        assert_eq!(found.units, 2);
        assert_eq!(found.pairs.len(), 1);
        assert_eq!(found.pairs[0].b.reference, "note-7");
        assert!(found.pairs[0].cross_repo, "a note has no repository");
        assert_eq!(text(&conn, "note-7")?, long("index"));
        Ok(())
    }

    /// The note chunk and the sections of one document are never paired with each other;
    /// a section still pairs with another note.
    #[test]
    fn document_sections_are_one_file() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut conn = store::writable(&temp.path().join("index.sqlite"))?;
        store::rebuild(&mut conn)?.commit()?;
        let long = |word: &str| format!("{word} ").repeat(80);
        for (reference, title, word) in [
            ("note-9", "[document] Plan", "outline"),
            ("note-9#setup", "[document] Plan — Setup", "setup"),
            ("note-9#setup/2", "[document] Plan — Setup", "more"),
            ("note-11", "[howto] Set up", "install"),
        ] {
            add(
                &conn,
                (reference, "note", "note", None),
                (Some("alpha"), None, title, 5),
                &long(word),
                &[1.0, 0.1],
            )?;
        }
        let found = candidates(&conn, Corpus::Docs, 10)?;
        assert_eq!(found.units, 4);
        assert!(
            found
                .pairs
                .iter()
                .all(|pair| pair.b.reference == "note-11" || pair.a.reference == "note-11"),
            "{:?}",
            found.pairs
        );
        assert_eq!(found.pairs.len(), 3);
        Ok(())
    }
}
