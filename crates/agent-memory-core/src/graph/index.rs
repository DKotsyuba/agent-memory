//! Compile graph observations from committed source snapshots and the language registry.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::Path,
    sync::{Arc, LazyLock},
    time::Instant,
};

use anyhow::{Context, Result};
use rayon::prelude::*;
use regex::Regex;
use rusqlite::{Transaction, params};
use sha2::{Digest, Sha256};

use crate::{
    chunk::{Chunk, Origin, Source, chunks, prefix},
    classify::FileKind,
    language::{
        Catalog, Facts, Key, LanguagePlugin, Link, Location, Resolve, Site, Symbol, Target,
    },
    redact::{Redactor, safe_identifier},
    reference::{FileRef, Lines},
    source::{Change, HistoryMatch, HistoryProjection, SnapshotFile, SourceBatch},
};

/// Chunk-to-node associations to attach after chunk rows and embeddings are inserted.
#[derive(Default)]
pub struct ChunkLinks(Vec<(String, i64)>, Vec<(&'static str, f64)>);

impl ChunkLinks {
    /// Wall time for the individual graph passes, excluding chunk staging.
    pub fn timings(&self) -> impl Iterator<Item = (&'static str, f64)> + '_ {
        self.1.iter().copied()
    }

    /// Add bindings produced outside the source graph passes, such as projected notes.
    pub fn extend(&mut self, bindings: impl IntoIterator<Item = (String, i64)>) {
        self.0.extend(bindings);
    }

    /// Reconcile chunk associations after a candidate graph has been published.
    pub fn reconcile(self, tx: &Transaction<'_>) -> Result<()> {
        super::publication::reconcile_bindings(tx, &self.0)
    }

    /// Attach indexed chunks to their graph targets inside the same writer transaction.
    pub fn attach(self, tx: &Transaction<'_>) -> Result<()> {
        let mut insert = tx.prepare_cached(
            "INSERT OR IGNORE INTO chunk_nodes(chunk_id,node_id) SELECT id,? FROM chunks WHERE ref=?",
        )?;
        for (reference, node) in self.0 {
            insert.execute(params![node, reference])?;
        }
        Ok(())
    }
}

struct File<'a> {
    file: &'a SnapshotFile,
    plugin: Option<&'a dyn LanguagePlugin>,
    language: Option<&'static str>,
    facts: Facts,
    extras: Vec<(&'a dyn LanguagePlugin, Facts)>,
    primary: bool,
    node: i64,
    symbols: Vec<i64>,
}

type SymbolLookup = HashMap<(usize, String), Vec<(i64, Option<String>)>>;

#[derive(Default)]
struct Index<'a> {
    files: Vec<File<'a>>,
    paths: HashMap<(&'a str, &'a str, &'a str), usize>,
    primary: HashMap<(&'a str, &'a str), usize>,
    directories: HashMap<(&'a str, &'a Path), Vec<usize>>,
    unique_paths: HashMap<&'a str, Option<usize>>,
    names: HashMap<String, Vec<(usize, i64)>>,
    keys: HashMap<Key, Vec<Target>>,
    node_file: HashMap<i64, usize>,
    symbols: SymbolLookup,
    repos: HashMap<String, i64>,
    commits: BTreeMap<String, i64>,
}

impl Catalog for Index<'_> {
    fn file(&self, repo: &str, rev: &str, path: &Path) -> Option<usize> {
        let path = path.to_str()?;
        self.paths
            .get(&(repo, rev, path))
            .or_else(|| self.primary.get(&(repo, path)))
            .copied()
    }

    fn files_in(&self, repo: &str, rev: &str, directory: &Path) -> Vec<usize> {
        let mut files: Vec<_> = self
            .directories
            .get(&(repo, directory))
            .into_iter()
            .flatten()
            .filter_map(|&id| {
                let at = self.location(id);
                self.file(repo, rev, at.path)
            })
            .collect();
        files.sort_unstable();
        files.dedup();
        files
    }

    fn location(&self, file: usize) -> Location<'_> {
        let file = &self.files[file];
        Location {
            repo: &file.file.repo,
            rev: &file.file.rev,
            path: Path::new(&file.file.path),
            body: &file.file.body,
            primary: file.primary,
        }
    }

    fn symbols(&self, file: usize, name: &str, owner: Option<&str>) -> Vec<Target> {
        self.symbols
            .get(&(file, name.into()))
            .into_iter()
            .flatten()
            .filter_map(|(id, typ)| {
                owner
                    .is_none_or(|owner| typ.as_deref() == Some(owner))
                    .then_some(Target::Node(*id))
            })
            .collect()
    }

    fn keyed(&self, key: &Key) -> Vec<Target> {
        let mut seen = HashSet::new();
        self.keys
            .get(key)
            .into_iter()
            .flatten()
            .copied()
            .filter(|target| seen.insert(*target))
            .collect()
    }

    fn facts(&self, file: usize) -> &Facts {
        &self.files[file].facts
    }

    fn binding(&self, file: usize, namespace: &str, alias: &str) -> Option<&crate::language::Link> {
        self.files[file]
            .extras
            .iter()
            .flat_map(|(_, facts)| &facts.links)
            .find(|link| link.namespace == namespace && link.alias.as_deref() == Some(alias))
    }

    fn target_file(&self, target: Target) -> Option<usize> {
        match target {
            Target::File(file) => Some(file),
            Target::Node(node) => self.node_file.get(&node).copied(),
        }
    }
}

struct Writer<'a> {
    tx: &'a Transaction<'a>,
    bindings: ChunkLinks,
    staged: bool,
    declaration_order: std::cell::RefCell<HashMap<i64, usize>>,
}

struct Node<'a> {
    reference: &'a str,
    kind: &'a str,
    file: Option<&'a SnapshotFile>,
    language: Option<&'a str>,
    key: Option<&'a str>,
    title: &'a str,
    body: Option<&'a str>,
    role: Option<&'a str>,
    site: Option<Site>,
}

impl Writer<'_> {
    /// Insert a typed node and its role and exact location.
    fn node(&self, row: Node<'_>) -> Result<i64> {
        let file = row.file;
        let sql = if self.staged {
            "INSERT INTO nodes(id,ref,kind,repo,rev,path,language,symbol_key,title,body)
             VALUES ((SELECT id FROM main.nodes WHERE ref=?1),?1,?2,?3,?4,?5,?6,?7,?8,?9)
             ON CONFLICT(ref) DO UPDATE SET ref=excluded.ref RETURNING id"
        } else {
            "INSERT INTO nodes(ref,kind,repo,rev,path,language,symbol_key,title,body) VALUES(?,?,?,?,?,?,?,?,?)
             ON CONFLICT(ref) DO UPDATE SET ref=excluded.ref RETURNING id"
        };
        let id = self.tx.prepare_cached(sql)?.query_row(
            params![
                row.reference,
                row.kind,
                file.map(|f| &f.repo),
                file.map(|f| &f.rev),
                file.map(|f| &f.path),
                row.language,
                row.key,
                row.title,
                row.body
            ],
            |row| row.get(0),
        )?;
        let mut order = self.declaration_order.borrow_mut();
        let ordinal = order.len();
        order.entry(id).or_insert(ordinal);
        if let Some(role) = row.role {
            self.tx
                .prepare_cached("INSERT OR IGNORE INTO node_roles(node_id,role) VALUES(?,?)")?
                .execute(params![id, role])?;
        }
        if let Some(site) = row.site {
            let sql = if self.staged {
                "INSERT INTO spans(id,node_id,kind,first_line,last_line,first_byte,end_byte) VALUES(
                   (SELECT old.id FROM main.spans old WHERE old.node_id=?1 AND old.kind=?2 AND
                        old.first_line=?3 AND old.last_line=?4 AND old.first_byte=?5 AND old.end_byte=?6
                        AND NOT EXISTS (SELECT 1 FROM temp.spans n WHERE n.id=old.id)
                    ORDER BY old.id LIMIT 1),?1,?2,?3,?4,?5,?6)"
            } else {
                "INSERT INTO spans(node_id,kind,first_line,last_line,first_byte,end_byte) VALUES(?,?,?,?,?,?)"
            };
            self.tx.prepare_cached(sql)?.execute(params![
                id,
                row.kind,
                site.lines.first as i64,
                site.lines.last as i64,
                site.start as i64,
                site.end as i64,
            ])?;
        }
        Ok(id)
    }

    /// Keep a typed edge only when both targets and its evidence are available.
    fn edge(&self, src: i64, dst: i64, kind: &str, confidence: f64, evidence: &str) -> Result<()> {
        if src != dst {
            self.tx.prepare_cached("INSERT OR IGNORE INTO edges(src,dst,type,confidence,evidence) VALUES(?,?,?,?,?)")?
                .execute(params![src,dst,kind,confidence,evidence])?;
        }
        Ok(())
    }

    /// Record an unresolved observation without promoting it to an inferred graph edge.
    fn unresolved(
        &self,
        node: i64,
        kind: &str,
        target: &str,
        evidence: &str,
        reason: &str,
    ) -> Result<()> {
        self.tx.prepare_cached("INSERT OR IGNORE INTO unresolved_links(owner,type,target,evidence,reason) VALUES(?,?,?,?,?)")?
            .execute(params![node,kind,target,evidence,reason])?;
        Ok(())
    }

    /// Match the independent FTS/embedding representation to its graph node.
    fn bind(&mut self, reference: &str, node: i64) {
        self.bindings.0.push((reference.into(), node));
    }
}

/// Index current snapshots, historical changes, and prose in the same transaction as retrieval chunks.
pub fn index(
    tx: &Transaction<'_>,
    batch: &mut SourceBatch,
    languages: &[&dyn LanguagePlugin],
    redactor: &Redactor,
) -> Result<ChunkLinks> {
    index_with_protocols(tx, batch, languages, &[], redactor)
}

/// Index language and protocol facts against the same immutable snapshots.
pub fn index_with_protocols(
    tx: &Transaction<'_>,
    batch: &mut SourceBatch,
    languages: &[&dyn LanguagePlugin],
    protocols: &[&dyn crate::protocol::ProtocolPlugin],
    redactor: &Redactor,
) -> Result<ChunkLinks> {
    index_with_ready_chunks(
        tx,
        batch,
        languages,
        protocols,
        redactor,
        |_| Ok(Vec::new()),
    )
}

/// Publish the finished chunk inputs before resolving history and contract relations.
pub fn index_with_ready_chunks(
    tx: &Transaction<'_>,
    batch: &mut SourceBatch,
    languages: &[&dyn LanguagePlugin],
    protocols: &[&dyn crate::protocol::ProtocolPlugin],
    redactor: &Redactor,
    ready: impl FnOnce(&[Chunk]) -> Result<Vec<Change>>,
) -> Result<ChunkLinks> {
    index_with_progress(tx, batch, languages, protocols, redactor, &|_, _| {}, ready)
}

/// A per-file stage of indexing that reports how many files it has finished.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexStage {
    /// Parsing source files in parallel. The count is completions, in any order.
    Parse,
    /// Declaring each file's nodes, symbols and chunks in file order.
    Declare,
}

/// Like [`index_with_ready_chunks`], reporting `progress(stage, files_finished)` as each
/// file completes a per-file stage. Parse completions arrive from worker threads.
pub fn index_with_progress(
    tx: &Transaction<'_>,
    batch: &mut SourceBatch,
    languages: &[&dyn LanguagePlugin],
    protocols: &[&dyn crate::protocol::ProtocolPlugin],
    redactor: &Redactor,
    progress: &(dyn Fn(IndexStage, usize) + Sync),
    ready: impl FnOnce(&[Chunk]) -> Result<Vec<Change>>,
) -> Result<ChunkLinks> {
    let mut writer = Writer {
        tx,
        bindings: ChunkLinks::default(),
        declaration_order: std::cell::RefCell::default(),
        staged: tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM temp.sqlite_schema WHERE name='graph_sequence')",
            [],
            |row| row.get(0),
        )?,
    };
    let mut graph = Index::default();
    let files = &batch.files;
    let started = Instant::now();
    let parsed = std::sync::atomic::AtomicUsize::new(0);
    let prepared: Vec<_> = files
        .par_iter()
        .map(|file| {
            let analysis = analyze(file, languages);
            let done = parsed.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            progress(IndexStage::Parse, done);
            analysis
        })
        .collect::<Result<_>>()?;
    writer
        .bindings
        .1
        .push(("language_parse", started.elapsed().as_secs_f64()));
    let started = Instant::now();
    for (i, (file, (plugin, language, facts, extras))) in files.iter().zip(prepared).enumerate() {
        let primary = batch
            .revisions
            .get(&file.repo)
            .and_then(|revs| revs.first())
            == Some(&file.rev);
        graph.paths.insert((&file.repo, &file.rev, &file.path), i);
        if primary {
            graph.primary.insert((&file.repo, &file.path), i);
            graph
                .unique_paths
                .entry(&file.path)
                .and_modify(|f| *f = None)
                .or_insert(Some(i));
        }
        graph
            .directories
            .entry((
                &file.repo,
                Path::new(&file.path).parent().unwrap_or(Path::new("")),
            ))
            .or_default()
            .push(i);
        graph.files.push(File {
            file,
            plugin,
            language,
            facts,
            extras,
            primary,
            node: 0,
            symbols: Vec::new(),
        });
    }

    for i in 0..graph.files.len() {
        graph.declare_file(i, &mut writer, &mut batch.chunks)?;
        progress(IndexStage::Declare, i + 1);
    }
    graph.bind_prose(&mut writer, &batch.chunks)?;
    writer
        .bindings
        .1
        .push(("declare", started.elapsed().as_secs_f64()));
    let changes = ready(&batch.chunks)?;
    let started = Instant::now();
    graph.links(&writer, redactor)?;
    writer
        .bindings
        .1
        .push(("syntax_links", started.elapsed().as_secs_f64()));
    let started = Instant::now();
    graph.mentions(&writer, &batch.chunks)?;
    writer
        .bindings
        .1
        .push(("mentions", started.elapsed().as_secs_f64()));
    let started = Instant::now();
    if !batch.changes.is_empty() {
        graph.history(&writer, &batch.changes, languages)?;
    }
    graph.history(&writer, &changes, languages)?;
    writer
        .bindings
        .1
        .push(("history_graph", started.elapsed().as_secs_f64()));
    let started = Instant::now();
    graph.contracts(&writer, protocols, redactor)?;
    writer
        .bindings
        .1
        .push(("protocols", started.elapsed().as_secs_f64()));
    Ok(writer.bindings)
}

type Analysis<'a> = (
    Option<&'a dyn LanguagePlugin>,
    Option<&'static str>,
    Facts,
    Vec<(&'a dyn LanguagePlugin, Facts)>,
);

static GENERATED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?im)^\s*(?://|/\*|\*|#).*?(?:@generated|automatically generated|do not edit)")
        .unwrap_or_else(|error| panic!("checked generated marker: {error}"))
});

/// Run the matching language and any plug-in that recognizes a manifest.
fn analyze<'a>(
    file: &SnapshotFile,
    languages: &'a [&'a dyn LanguagePlugin],
) -> Result<Analysis<'a>> {
    let path = Path::new(&file.path);
    let primary = languages
        .iter()
        .find_map(|plugin| plugin.grammar(path).map(|grammar| (*plugin, grammar)));
    let extras = languages
        .iter()
        .filter_map(|plugin| {
            let facts = plugin.manifest(path, &file.body);
            (!facts.symbols.is_empty() || !facts.links.is_empty()).then_some((*plugin, facts))
        })
        .collect();
    if let Some((plugin, grammar)) = primary
        && !GENERATED.is_match(prefix(&file.body, 800))
    {
        let mut facts = plugin
            .analyze(path, &file.body)
            .with_context(|| format!("parse {}", file.path))?;
        facts.order_symbols();
        return Ok((Some(plugin), Some(grammar.name), facts, extras));
    }
    Ok((None, None, Facts::default(), extras))
}

impl<'a> Index<'a> {
    /// Register a workspace repo node on first use.
    fn repo(&mut self, writer: &Writer<'_>, repo: &str) -> Result<i64> {
        if let Some(&node) = self.repos.get(repo) {
            return Ok(node);
        }
        let node = writer.node(Node {
            reference: repo,
            kind: "repo",
            file: None,
            language: None,
            key: None,
            title: repo,
            body: None,
            role: None,
            site: None,
        })?;
        self.repos.insert(repo.into(), node);
        Ok(node)
    }

    /// Register file, declarations, docs, and high-value spans before linking cross-file observations.
    fn declare_file(
        &mut self,
        idx: usize,
        writer: &mut Writer<'_>,
        output: &mut Vec<Chunk>,
    ) -> Result<()> {
        let file = self.files[idx].file;
        let lang = self.files[idx].language;
        let root = self.repo(writer, &file.repo)?;
        let base = file_ref(file, None, None);
        let role = if file.kind == FileKind::Doc {
            "doc"
        } else if test_path(&file.path)
            || self.files[idx]
                .plugin
                .is_some_and(|plugin| plugin.is_test(Path::new(&file.path)))
        {
            "test"
        } else {
            "production"
        };
        let node = writer.node(Node {
            reference: &base,
            kind: if file.kind == FileKind::Migration {
                "migration"
            } else {
                "file"
            },
            file: Some(file),
            language: lang,
            key: None,
            title: &file.path,
            body: None,
            role: Some(role),
            site: None,
        })?;
        self.files[idx].node = node;
        self.node_file.insert(node, idx);
        writer.edge(root, node, "defines", 1.0, &base)?;

        let mut rows = chunks(
            Origin::GitFile {
                repo: &file.repo,
                rev: &file.rev,
                path: &file.path,
                kind: file.kind,
            },
            None,
            &format!("{} {}", file.repo, file.path),
            &file.body,
        );
        for row in &mut rows {
            row.role = role;
            let target = if row.source == Source::Doc {
                let doc = writer.node(Node {
                    reference: &row.reference,
                    kind: "doc section",
                    file: Some(file),
                    language: lang,
                    key: None,
                    title: &row.title,
                    body: None,
                    role: Some("doc"),
                    site: None,
                })?;
                writer.edge(node, doc, "defines", 1.0, &row.reference)?;
                doc
            } else {
                node
            };
            writer.bind(&row.reference, target);
        }
        output.extend(rows);

        let parsed = &self.files[idx];
        let mut symbols = Vec::new();
        let mut symbol_roles = Vec::new();
        for (ordinal, symbol) in parsed.facts.symbols.iter().enumerate() {
            let parent = enclosing(&parsed.facts.symbols[..ordinal], symbol.site);
            let role = if symbol.test || parent.is_some_and(|i| symbol_roles[i] == "test") {
                "test"
            } else {
                role
            };
            let reference = file_ref(file, Some(symbol.site.lines), Some(100_000 + ordinal));
            let title = format!(
                "{} {} {} ({})",
                file.repo, file.path, symbol.name, symbol.kind
            );
            let body = symbol.site.text(&file.body);
            let n = writer.node(Node {
                reference: &reference,
                kind: "symbol",
                file: Some(file),
                language: lang,
                key: Some(&symbol.name),
                title: &title,
                body: None,
                role: Some(role),
                site: Some(symbol.site),
            })?;
            writer.edge(
                parent.map_or(node, |i| symbols[i]),
                n,
                "defines",
                1.0,
                &reference,
            )?;
            if symbol.kind != "field" {
                output.push(graph_chunk(
                    file,
                    reference,
                    title,
                    body,
                    symbol.site.lines,
                    role,
                ));
                writer.bind(&output.last().context("missing symbol chunk")?.reference, n);
            }
            symbols.push(n);
            symbol_roles.push(role);
            self.node_file.insert(n, idx);
            if symbol.kind != "field" {
                if parsed.primary {
                    self.names
                        .entry(symbol.name.clone())
                        .or_default()
                        .push((idx, n));
                }
                self.symbols
                    .entry((idx, symbol.name.clone()))
                    .or_default()
                    .push((n, symbol.owner.clone()));
            }
            for key in &symbol.keys {
                self.keys
                    .entry(key.clone())
                    .or_default()
                    .push(Target::Node(n));
            }
        }
        let mut comments = parsed.facts.docs.iter().enumerate().peekable();
        while let Some((ordinal, comment)) = comments.next() {
            let owner = comment
                .owner
                .and_then(|site| enclosing(&parsed.facts.symbols, site));
            let target = owner.map_or(node, |i| symbols[i]);
            let title = format!(
                "{} {} {} doc comment",
                file.repo,
                file.path,
                owner.map_or("", |i| &parsed.facts.symbols[i].name)
            );
            let mut merged = comment.site;
            let mut group = vec![(ordinal, comment)];
            while let Some(&(next_index, next)) = comments.peek() {
                if next.owner != comment.owner || next.site.lines.first != merged.lines.last + 1 {
                    break;
                }
                merged.end = next.site.end;
                merged.lines.last = next.site.lines.last;
                group.push((next_index, next));
                comments.next();
            }
            let reference = file_ref(file, Some(merged.lines), Some(200_000 + ordinal));
            let n = writer.node(Node {
                reference: &reference,
                kind: "doc comment",
                file: Some(file),
                language: lang,
                key: None,
                title: &title,
                body: None,
                role: Some("doc"),
                site: Some(merged),
            })?;
            for (_, line) in group {
                writer.edge(
                    n,
                    target,
                    "documents",
                    1.0,
                    &file_ref(file, Some(line.site.lines), None),
                )?;
            }
            output.push(graph_chunk(
                file,
                reference,
                title,
                merged.text(&file.body),
                merged.lines,
                owner.map_or(role, |i| symbol_roles[i]),
            ));
            writer.bind(
                &output
                    .last()
                    .context("missing documentation chunk")?
                    .reference,
                n,
            );
        }

        for (ordinal, (i, span)) in selected_spans(&parsed.facts).into_iter().enumerate() {
            let title = format!(
                "{} {} {} {}",
                file.repo, file.path, parsed.facts.symbols[i].name, span.kind
            );
            let reference = file_ref(file, Some(span.site.lines), Some(300_000 + ordinal));
            let n = writer.node(Node {
                reference: &reference,
                kind: "source span",
                file: Some(file),
                language: lang,
                key: Some(span.kind),
                title: &title,
                body: None,
                role: Some(symbol_roles[i]),
                site: Some(span.site),
            })?;
            writer.edge(n, symbols[i], "part_of", 1.0, &reference)?;
            output.push(graph_chunk(
                file,
                reference,
                title,
                span.site.text(&file.body),
                span.site.lines,
                symbol_roles[i],
            ));
            writer.bind(
                &output.last().context("missing evidence chunk")?.reference,
                n,
            );
        }

        for (_, extra) in &parsed.extras {
            for symbol in &extra.symbols {
                let n = writer.node(Node {
                    reference: &format!("{base}#package-{}", symbol.name),
                    kind: "package",
                    file: Some(file),
                    language: lang,
                    key: Some(&symbol.name),
                    title: &symbol.name,
                    body: None,
                    role: None,
                    site: None,
                })?;
                writer.edge(node, n, "defines", 1.0, &base)?;
                self.node_file.insert(n, idx);
                for key in &symbol.keys {
                    self.keys
                        .entry(key.clone())
                        .or_default()
                        .push(Target::Node(n));
                }
            }
        }
        self.files[idx].symbols = symbols;
        Ok(())
    }

    /// Bind commit and report chunks to a stable per-record node.
    fn bind_prose(&mut self, writer: &mut Writer<'_>, rows: &[Chunk]) -> Result<()> {
        let mut records = HashMap::new();
        for row in rows
            .iter()
            .filter(|row| matches!(row.source, Source::Commit | Source::Report | Source::Pool))
        {
            let base = row
                .reference
                .split_once('#')
                .map_or(row.reference.as_str(), |(base, _)| base);
            let node = if let Some(&id) = records.get(base) {
                id
            } else {
                let kind = match row.source {
                    Source::Commit => "commit",
                    Source::Pool => "pool record",
                    _ => "agent report",
                };
                let n = writer.node(Node {
                    reference: base,
                    kind,
                    file: None,
                    language: None,
                    key: None,
                    title: &row.title,
                    body: None,
                    role: Some(row.role),
                    site: None,
                })?;
                if let Some(repo) = &row.repo {
                    writer
                        .tx
                        .prepare_cached("UPDATE nodes SET repo=?,rev=? WHERE id=?")?
                        .execute(params![repo, row.rev, n])?;
                    if row.source == Source::Commit {
                        let r = self.repo(writer, repo)?;
                        writer.edge(r, n, "defines", 1.0, base)?;
                        self.commits.insert(base.into(), n);
                    }
                }
                records.insert(base, n);
                n
            };
            writer.bind(&row.reference, node);
        }
        Ok(())
    }

    /// Resolve local observations per file, then apply them in deterministic file order.
    fn links(&self, writer: &Writer<'_>, redactor: &Redactor) -> Result<()> {
        let planned: Vec<_> = {
            let order = writer.declaration_order.borrow();
            let stable: &HashMap<i64, usize> = &order;
            self.files
                .par_iter()
                .enumerate()
                .map(|(index, file)| self.resolve_links(index, file, redactor, stable))
                .collect()
        };
        for (file, observations) in self.files.iter().zip(planned) {
            for (link, source, mut targets) in observations {
                let evidence = format!(
                    "{} [{}]",
                    file_ref(file.file, Some(link.site.lines), None),
                    prefix(&link.target, 160)
                );
                if targets.is_empty()
                    && matches!(link.kind, "imports" | "depends_on")
                    && external_name(&link.target)
                {
                    let name = prefix(&link.target, 160);
                    let reference = format!("external:{}:{name}", link.namespace);
                    targets.push(writer.node(Node {
                        reference: &reference,
                        kind: "external package/module",
                        file: None,
                        language: file.language,
                        key: None,
                        title: name,
                        body: None,
                        role: None,
                        site: None,
                    })?);
                }
                if targets.len() == 1
                    || matches!(link.kind, "styles")
                    || link.namespace.starts_with("dom-")
                    || link.namespace == "i18n-label"
                {
                    for target in targets.iter().take(16) {
                        let (src, dst) = if link.reverse {
                            (*target, source)
                        } else {
                            (source, *target)
                        };
                        writer.edge(src, dst, link.kind, link.confidence, &evidence)?;
                    }
                }
                if targets.len() != 1
                    && (!(matches!(link.kind, "styles") || link.namespace == "i18n-label")
                        || targets.is_empty())
                {
                    writer.unresolved(
                        source,
                        link.kind,
                        &link.target,
                        &evidence,
                        if targets.is_empty() {
                            "no indexed target"
                        } else {
                            "ambiguous target"
                        },
                    )?;
                }
            }
        }
        Ok(())
    }

    fn resolve_links<'b>(
        &self,
        index: usize,
        file: &'b File<'_>,
        redactor: &Redactor,
        order: &HashMap<i64, usize>,
    ) -> Vec<(&'b Link, i64, Vec<i64>)> {
        let mut links = Vec::new();
        for (plugin, facts) in file
            .plugin
            .into_iter()
            .map(|p| (p, &file.facts))
            .chain(file.extras.iter().map(|(p, f)| (*p, f)))
        {
            for link in &facts.links {
                if link.target.is_empty() || !safe_identifier(redactor, &link.target) {
                    continue;
                }
                let owner = enclosing(&file.facts.symbols, link.site);
                let source = owner.map_or(file.node, |n| file.symbols[n]);
                let context = Resolve {
                    catalog: self,
                    file: index,
                    facts,
                    owner: owner.map(|n| &file.facts.symbols[n]),
                };
                let mut targets: Vec<_> = plugin
                    .resolve(&context, link)
                    .into_iter()
                    .map(|target| match target {
                        Target::Node(id) => id,
                        Target::File(index) => self.files[index].node,
                    })
                    .filter(|&id| id != source)
                    .collect();
                targets.sort_unstable_by_key(|target| {
                    order.get(target).copied().unwrap_or(usize::MAX)
                });
                targets.dedup();
                links.push((link, source, targets));
            }
        }
        links
    }

    /// Link factual path, symbol, and commit mentions grounded in prose.
    fn mentions(&self, writer: &Writer<'_>, rows: &[Chunk]) -> Result<()> {
        let mut nodes: HashMap<&str, i64> = writer
            .bindings
            .0
            .iter()
            .map(|(r, n)| (r.as_str(), *n))
            .collect();
        for row in rows.iter().filter(|row| {
            matches!(
                row.source,
                Source::Doc | Source::Report | Source::Commit | Source::Pool
            )
        }) {
            let Some(source) = nodes.remove(row.reference.as_str()) else {
                continue;
            };
            let edge = if row.source == Source::Doc {
                "documents"
            } else {
                "mentions"
            };
            for (offset, line) in row.body.lines().enumerate() {
                let evidence = std::cell::OnceCell::new();
                let tell = |dst, kind, confidence| {
                    let evidence = evidence
                        .get_or_init(|| format!("{}:{}", row.reference, row.lines.first + offset));
                    writer.edge(source, dst, kind, confidence, evidence)
                };
                for m in PATH.captures_iter(if line.contains('.') { line } else { "" }) {
                    if let Some(path) = m.get(1)
                        && let Some(file) = self.prose_path(row, path.as_str())
                    {
                        let target = &self.files[file];
                        tell(target.node, edge, 0.95)?;
                        if let Some(number) =
                            m.get(2).and_then(|n| n.as_str().parse::<usize>().ok())
                            && let Some((_, id)) = target
                                .facts
                                .symbols
                                .iter()
                                .zip(&target.symbols)
                                .filter(|(s, _)| {
                                    s.site.lines.first <= number && number <= s.site.lines.last
                                })
                                .min_by_key(|(s, _)| s.site.end - s.site.start)
                        {
                            tell(*id, "mentions", 0.9)?;
                        }
                    }
                }
                for m in COMMIT.find_iter(if line.contains('@') { line } else { "" }) {
                    let token = m.as_str();
                    let mut found = self
                        .commits
                        .range(token.to_owned()..)
                        .take_while(|(k, _)| k.starts_with(token));
                    if let Some((_, id)) = found.next()
                        && found.next().is_none()
                    {
                        tell(*id, "mentions", 1.0)?;
                    }
                }
                if row.source != Source::Commit && line.contains('`') {
                    for m in BACKTICK.captures_iter(line) {
                        let name = m
                            .get(1)
                            .map_or("", |m| m.as_str())
                            .rsplit([':', '.'])
                            .next()
                            .unwrap_or_default();
                        let all = self.names.get(name).map(Vec::as_slice).unwrap_or_default();
                        let mut local = all.iter().filter(|(file, _)| {
                            row.repo.as_deref() == Some(&self.files[*file].file.repo)
                        });
                        let first = local.next();
                        let choice = match (first, local.next(), all) {
                            (Some((_, id)), None, _) => Some(*id),
                            (None, _, [(_, id)]) => Some(*id),
                            _ => None,
                        };
                        if let Some(id) = choice {
                            tell(id, edge, 0.7)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Resolve exact repo-qualified references, then same-repo paths, then unique paths.
    fn prose_path(&self, row: &Chunk, path: &str) -> Option<usize> {
        let rev = row.rev.as_deref().unwrap_or("");
        let mut tail = path.trim_start_matches('/');
        let mut previous = "";
        while let Some((part, rest)) = tail.split_once('/') {
            if self.repos.contains_key(part) {
                let relative = if previous == "worktrees" {
                    rest.split_once('/').map_or(rest, |(_, file)| file)
                } else {
                    rest
                };
                if let Some(file) = self.file(part, rev, Path::new(relative)) {
                    return Some(file);
                }
            }
            previous = part;
            tail = rest;
        }
        row.repo
            .as_deref()
            .and_then(|repo| self.file(repo, row.rev.as_deref().unwrap_or(""), Path::new(path)))
            .or_else(|| self.unique_paths.get(path).copied().flatten())
    }

    /// Materialize exact historical declarations touched by first-parent diff hunks.
    fn history(
        &self,
        writer: &Writer<'_>,
        changes: &[Change],
        languages: &[&dyn LanguagePlugin],
    ) -> Result<()> {
        let mut historical = HashMap::<String, i64>::new();
        let mut current_digests = HashMap::new();
        let fallback = project_history(changes, languages)?;
        for (change, fallback) in changes.iter().zip(fallback) {
            let commit = format!("{}@{}", change.repo, change.commit);
            let Some(&id) = self.commits.get(&commit) else {
                continue;
            };
            let current = self.file(&change.repo, &change.rev, Path::new(&change.path));
            let location = format!("{}@{}:{}", change.repo, change.rev, change.path);
            let file = if let Some(file) = current {
                self.files[file].node
            } else {
                let file = SnapshotFile {
                    repo: change.repo.clone(),
                    rev: change.rev.clone(),
                    path: change.path.clone(),
                    kind: FileKind::Code,
                    body: String::new(),
                };
                let node = writer.node(Node {
                    reference: &location,
                    kind: "file",
                    file: Some(&file),
                    language: None,
                    key: None,
                    title: &change.path,
                    body: None,
                    role: Some("production"),
                    site: None,
                })?;
                if let Some(&repo) = self.repos.get(&change.repo) {
                    writer.edge(repo, node, "defines", 1.0, &location)?;
                }
                node
            };
            writer.edge(
                id,
                file,
                "changes",
                1.0,
                &format!("{commit}:{}", change.path),
            )?;
            let Some(projection) = change.projection.as_ref().or(fallback.as_ref()) else {
                continue;
            };
            let active = current.filter(|&i| {
                *current_digests.entry(i).or_insert_with(|| {
                    <[u8; 32]>::from(Sha256::digest(self.files[i].file.body.as_bytes()))
                }) == projection.digest
            });
            let active_matches;
            let matches = if let Some(i) = active {
                let active_file = &self.files[i];
                active_matches = history_matches(
                    &active_file.file.body,
                    &active_file.facts.symbols,
                    &change.ranges,
                );
                active_matches.as_slice()
            } else {
                projection.matches.as_slice()
            };
            for found in matches {
                let evidence = format!("{location}:{}-{}", found.hunk.first, found.hunk.last);
                let node = if let Some(idx) = active {
                    self.files[idx].symbols[found.ordinal]
                } else {
                    let f = SnapshotFile {
                        repo: change.repo.clone(),
                        rev: change.rev.clone(),
                        path: change.path.clone(),
                        kind: FileKind::Code,
                        body: String::new(),
                    };
                    let reference =
                        file_ref(&f, Some(found.site.lines), Some(100_000 + found.ordinal));
                    if let Some(&node) = historical.get(&reference) {
                        node
                    } else {
                        let n = writer.node(Node {
                            reference: &reference,
                            kind: "symbol",
                            file: Some(&f),
                            language: languages
                                .iter()
                                .find_map(|p| p.grammar(Path::new(&change.path)))
                                .map(|g| g.name),
                            key: Some(&found.name),
                            title: &found.name,
                            body: Some(&found.preview),
                            role: Some(if found.test || test_path(&change.path) {
                                "test"
                            } else {
                                "production"
                            }),
                            site: Some(found.site),
                        })?;
                        writer.edge(file, n, "defines", 1.0, &reference)?;
                        historical.insert(reference, n);
                        n
                    }
                };
                writer.edge(id, node, "changes", 1.0, &evidence)?;
            }
        }
        Ok(())
    }
}

/// Parse each distinct historical blob once and retain only declarations that intersect its hunks.
pub fn project_history(
    changes: &[Change],
    languages: &[&dyn LanguagePlugin],
) -> Result<Vec<Option<HistoryProjection>>> {
    let variants: HashMap<_, _> = changes
        .iter()
        .filter(|row| row.projection.is_none())
        .filter_map(|row| {
            let body = row.body.as_ref()?;
            let grammar = languages
                .iter()
                .find_map(|lang| lang.grammar(Path::new(&row.path)))?;
            Some((
                (Arc::as_ptr(body).cast::<u8>() as usize, grammar.name),
                (grammar, body),
            ))
        })
        .collect();
    let parsed: HashMap<_, _> = variants
        .into_par_iter()
        .map(|(key, (grammar, body))| {
            let facts = grammar.parse(body)?.1;
            Ok::<_, anyhow::Error>((
                key,
                (
                    <[u8; 32]>::from(Sha256::digest(body.as_bytes())),
                    facts.symbols,
                ),
            ))
        })
        .collect::<Result<_>>()?;
    Ok(changes
        .iter()
        .map(|row| {
            if row.projection.is_some() {
                return None;
            }
            let body = row.body.as_ref()?;
            let grammar = languages
                .iter()
                .find_map(|lang| lang.grammar(Path::new(&row.path)))?;
            let (digest, symbols) =
                parsed.get(&(Arc::as_ptr(body).cast::<u8>() as usize, grammar.name))?;
            Some(HistoryProjection {
                digest: *digest,
                matches: history_matches(body, symbols, &row.ranges),
            })
        })
        .collect())
}

fn history_matches(body: &str, symbols: &[Symbol], ranges: &[Lines]) -> Vec<HistoryMatch> {
    let mut matched = Vec::new();
    for &hunk in ranges {
        let possible: Vec<_> = symbols
            .iter()
            .enumerate()
            .filter(|(_, symbol)| {
                symbol.site.lines.first <= hunk.last && hunk.first <= symbol.site.lines.last
            })
            .collect();
        for &(ordinal, symbol) in &possible {
            if !possible
                .iter()
                .any(|(_, other)| symbol.site != other.site && symbol.site.contains(other.site))
            {
                matched.push(HistoryMatch {
                    ordinal,
                    hunk,
                    site: symbol.site,
                    name: symbol.name.clone(),
                    preview: prefix(symbol.site.text(body), 1600).into(),
                    test: symbol.test,
                });
            }
        }
    }
    matched
}

static PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"(?i)\b((?:[\w.-]+/)*[\w.-]+\.(?:rs|tsx?|jsx?|py|sql|toml|json|go|c|h|cpp|md|sh|css|scss|html))(?::[Ll]?(\d+))?\b",
).unwrap_or_else(|error| panic!("checked path regex: {error}"))
});
static COMMIT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[\w.-]+@[0-9a-f]{7,64}\b")
        .unwrap_or_else(|error| panic!("checked commit regex: {error}"))
});
static BACKTICK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\x60([\w:.$]{5,})(?:\(\))?\x60")
        .unwrap_or_else(|error| panic!("checked symbol regex: {error}"))
});

/// Choose the tightest enclosing declaration.
fn enclosing(symbols: &[Symbol], site: Site) -> Option<usize> {
    let before = symbols.partition_point(|symbol| symbol.site.start <= site.start);
    symbols[..before]
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, symbol)| symbol.site.contains(site))
        .min_by_key(|(_, symbol)| symbol.site.end - symbol.site.start)
        .map(|(index, _)| index)
}

/// Select distinct whole-syntax spans for long definitions.
fn selected_spans(facts: &Facts) -> Vec<(usize, &crate::language::SyntaxSpan)> {
    let mut by_symbol = BTreeMap::<usize, Vec<&crate::language::SyntaxSpan>>::new();
    for span in &facts.spans {
        if let Some(i) = enclosing(&facts.symbols, span.site) {
            let parent = &facts.symbols[i];
            if matches!(parent.kind.as_str(), "function" | "method")
                && parent.site.lines.last >= parent.site.lines.first + 22
                && parent.site.end - parent.site.start >= 1200
                && span.site.lines.first >= parent.site.lines.first + 5
            {
                by_symbol.entry(i).or_default().push(span);
            }
        }
    }
    let mut selected = Vec::new();
    for (i, spans) in by_symbol {
        let first = facts.symbols[i].site.lines.first;
        let mut lines = vec![first];
        for category in ["sql", "branch", "exit", "branch"] {
            let best = spans
                .iter()
                .copied()
                .filter(|span| {
                    let kind = match span.kind {
                        "guard" | "match-arm" => "branch",
                        "return" | "error" => "exit",
                        other => other,
                    };
                    kind == category
                        && lines
                            .iter()
                            .all(|line| line.abs_diff(span.site.lines.first) >= 8)
                })
                .max_by_key(|span| {
                    (
                        lines
                            .iter()
                            .map(|line| line.abs_diff(span.site.lines.first))
                            .min()
                            .unwrap_or_default(),
                        std::cmp::Reverse(span.site.lines.first),
                    )
                });
            if let Some(span) = best {
                lines.push(span.site.lines.first);
                selected.push((i, span));
            }
        }
    }
    selected
}

/// Construct a supplemental chunk without changing the existing source classes.
fn graph_chunk(
    file: &SnapshotFile,
    reference: String,
    title: String,
    body: &str,
    lines: Lines,
    role: &'static str,
) -> Chunk {
    Chunk {
        reference,
        source: Source::Code,
        file_kind: Some(file.kind),
        record_id: None,
        repo: Some(file.repo.clone()),
        rev: Some(file.rev.clone()),
        path: Some(file.path.clone()),
        lines,
        role,
        date: None,
        title,
        body: prefix(body, 4200).into(),
    }
}

/// Canonical source reference with disambiguation for multiple observations on one line.
fn file_ref(file: &SnapshotFile, lines: Option<Lines>, part: Option<usize>) -> String {
    FileRef {
        repo: &file.repo,
        rev: &file.rev,
        path: &file.path,
        lines,
        part,
    }
    .to_string()
}

/// Recognize conventional language-neutral test directories before language-specific detection.
fn test_path(path: &str) -> bool {
    path.split('/')
        .any(|p| matches!(p, "test" | "tests" | "__tests__" | "fixture" | "fixtures"))
        || [".test.", ".spec.", "_test."]
            .iter()
            .any(|p| path.contains(p))
}

/// Avoid representing unresolved relative or dynamic references as external packages.
fn external_name(name: &str) -> bool {
    !name.starts_with(['.', '/'])
        && !name.starts_with("crate::")
        && !name.starts_with("self::")
        && !name.starts_with("super::")
        && !name.contains([' ', '\n', '{', '}'])
}

#[path = "contracts.rs"]
mod contracts;
