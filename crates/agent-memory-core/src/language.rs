//! Parser and resolution contracts shared by independent language plug-ins.

use std::{
    path::{Component, Path, PathBuf},
    sync::OnceLock,
};

use anyhow::{Context, Result};
use tree_sitter::{Language, Node, Parser, Query, QueryCursor, StreamingIterator, Tree};

use crate::reference::Lines;

/// Grammar and embedded query, compiled once for all files using the same grammar.
pub struct Grammar {
    /// Stable language name for graph metadata.
    pub name: &'static str,
    language: Language,
    pattern: &'static str,
    query: OnceLock<Result<Query, tree_sitter::QueryError>>,
}

/// Exact coordinates in the redacted snapshot text.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub struct Site {
    /// Inclusive UTF-8 byte offset.
    pub start: usize,
    /// Exclusive UTF-8 byte offset.
    pub end: usize,
    /// Inclusive one-based source lines.
    pub lines: Lines,
}

impl Site {
    /// Convert a syntax node to a source location.
    pub fn from_node(node: Node<'_>) -> Self {
        Self {
            start: node.start_byte(),
            end: node.end_byte(),
            lines: Lines {
                first: node.start_position().row + 1,
                last: (node.end_position().row + usize::from(node.end_position().column != 0))
                    .max(node.start_position().row + 1),
            },
        }
    }

    /// Check whether this location encloses another one.
    pub fn contains(self, other: Self) -> bool {
        self.start <= other.start && other.end <= self.end
    }

    /// Slice the original snapshot at this location.
    pub fn text(self, source: &str) -> &str {
        source.get(self.start..self.end).unwrap_or_default()
    }
}

/// A definition or referenceable resource declared in a file.
#[derive(Debug)]
pub struct Symbol {
    /// Name for local resolution and search.
    pub name: String,
    /// Language-defined declaration class.
    pub kind: String,
    /// Declaration coordinates.
    pub site: Site,
    /// Receiver or enclosing type, when statically known.
    pub owner: Option<String>,
    /// Additional language-defined namespace keys.
    pub keys: Vec<Key>,
    /// True for explicit test/cfg/fixture declarations.
    pub test: bool,
}

/// A reusable reference key such as a package name or a stylesheet selector.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Key(pub &'static str, pub String);

/// Syntax-site observation. Its enclosing declaration is inferred from coordinates.
#[derive(Debug)]
pub struct Link {
    /// Graph edge label.
    pub kind: &'static str,
    /// Spelling or normalized key at the site.
    pub target: String,
    /// Referring source location.
    pub site: Site,
    /// Resolution namespace selected by the plug-in.
    pub namespace: &'static str,
    /// Confidence before cross-file resolution.
    pub confidence: f64,
    /// Swap source and target after resolution for reverse provenance.
    pub reverse: bool,
    /// Local binding used for qualified-name resolution.
    pub alias: Option<String>,
    /// Manifest destination hint, such as a package path or Git repository.
    pub hint: Option<String>,
}

impl Link {
    /// Construct a normal outgoing observation with the plug-in's evidence quality.
    pub fn new(
        kind: &'static str,
        namespace: &'static str,
        target: String,
        site: Site,
        confidence: f64,
    ) -> Self {
        Self {
            kind,
            namespace,
            target,
            site,
            confidence,
            reverse: false,
            alias: None,
            hint: None,
        }
    }
}

/// A documentation comment, optionally attached to an enclosing declaration.
#[derive(Debug)]
pub struct Comment {
    /// Comment source location.
    pub site: Site,
    /// Coordinates of the documented declaration, when identifiable.
    pub owner: Option<Site>,
}

/// High-value evidence inside a larger declaration.
#[derive(Debug)]
pub struct SyntaxSpan {
    /// Evidence classification such as guard, match arm, or SQL.
    pub kind: &'static str,
    /// Full syntactic range of the evidence.
    pub site: Site,
}

/// Parser outputs consumed by the graph builder.
#[derive(Debug, Default)]
pub struct Facts {
    /// Declarations and resources.
    pub symbols: Vec<Symbol>,
    /// Attached or file-level comments.
    pub docs: Vec<Comment>,
    /// Imports, calls, and other syntactically observed links.
    pub links: Vec<Link>,
    /// Candidate evidence ranges.
    pub spans: Vec<SyntaxSpan>,
}

impl Facts {
    /// Sort and deduplicate postprocessed declarations before building parent and span indexes.
    pub fn order_symbols(&mut self) {
        self.symbols
            .sort_by_key(|s| (s.site.start, std::cmp::Reverse(s.site.end)));
        self.symbols
            .dedup_by(|a, b| a.site == b.site && a.name == b.name);
    }
}

/// A nonmutating view of the workspace resolving relative files and typed declarations.
pub trait Catalog {
    /// Find a file index by repo, preferred revision, and normalized relative path.
    fn file(&self, repo: &str, rev: &str, path: &Path) -> Option<usize>;
    /// Return the effective files in one repository-relative directory.
    fn files_in(&self, repo: &str, rev: &str, directory: &Path) -> Vec<usize>;
    /// Resolve a file index to the coordinates and text available to this build.
    fn location(&self, file: usize) -> Location<'_>;
    /// Find definitions with a name in a specific file, optionally constrained by receiver type.
    fn symbols(&self, file: usize, name: &str, owner: Option<&str>) -> Vec<Target>;
    /// Look up a shared resource key, preserving repository and snapshot provenance.
    fn keyed(&self, key: &Key) -> Vec<Target>;
    /// Return language observations for a known source file.
    fn facts(&self, file: usize) -> &Facts;
    /// Read resolved or declared dependency bindings in a manifest.
    fn binding(&self, file: usize, namespace: &str, alias: &str) -> Option<&Link>;
    /// Return the catalog file containing the target declaration.
    fn target_file(&self, target: Target) -> Option<usize>;
}

/// A snapshot file visible to language resolvers.
#[derive(Clone, Copy)]
pub struct Location<'a> {
    /// Workspace member name.
    pub repo: &'a str,
    /// Git commit ID.
    pub rev: &'a str,
    /// Repository-relative path.
    pub path: &'a Path,
    /// Redacted snapshot body.
    pub body: &'a str,
    /// True at the member's origin/main revision.
    pub primary: bool,
}

/// Opaque catalog target used only for the current graph build.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Target {
    /// File index in the current catalog.
    File(usize),
    /// Graph declaration node ID.
    Node(i64),
}

/// Resolve an observation using source and workspace context.
pub struct Resolve<'a> {
    /// Workspace file and declaration lookups.
    pub catalog: &'a dyn Catalog,
    /// File containing the observation.
    pub file: usize,
    /// All observations from that file, including its import aliases.
    pub facts: &'a Facts,
    /// Nearest enclosing declaration and receiver.
    pub owner: Option<&'a Symbol>,
}

impl Resolve<'_> {
    /// Resolve a repository-relative path against the caller's snapshot.
    pub fn file(&self, path: &Path) -> Option<usize> {
        let loc = self.catalog.location(self.file);
        self.catalog.file(loc.repo, loc.rev, &normalize(path))
    }

    /// Read the nearest ancestor manifest of this name.
    pub fn manifest(&self, name: &str) -> Option<usize> {
        self.catalog
            .location(self.file)
            .path
            .parent()?
            .ancestors()
            .find_map(|dir| self.file(&dir.join(name)))
    }

    /// Resolve a keyed resource within the effective snapshot, preferring the current repository.
    pub fn resources(&self, key: Key) -> Vec<Target> {
        let loc = self.catalog.location(self.file);
        let all: Vec<_> = self
            .catalog
            .keyed(&key)
            .into_iter()
            .filter(|target| {
                self.catalog.target_file(*target).is_some_and(|file| {
                    let found = self.catalog.location(file);
                    found.primary || found.repo == loc.repo && found.rev == loc.rev
                })
            })
            .collect();
        let same: Vec<_> = all
            .iter()
            .copied()
            .filter(|target| {
                self.catalog
                    .target_file(*target)
                    .is_some_and(|file| self.catalog.location(file).repo == loc.repo)
            })
            .collect();
        if same.is_empty() { all } else { same }
    }
}

/// Lexically normalize a repository-relative path without accessing a checkout.
pub fn normalize(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir if result.file_name().is_some_and(|name| name != "..") => {
                result.pop();
            }
            _ => result.push(component),
        }
    }
    result
}

/// Parser and name resolution for one language or related set of grammars.
pub trait LanguagePlugin: Sync {
    /// Identify the concrete parser in a local cache namespace.
    fn parser_id(&self) -> &'static str {
        std::any::type_name::<Self>()
    }

    /// Select a grammar by the committed path.
    fn grammar(&self, path: &Path) -> Option<&'static Grammar>;

    /// Extract symbols and links from one committed file.
    fn analyze(&self, path: &Path, source: &str) -> Result<Facts> {
        Ok(match self.grammar(path) {
            Some(grammar) => grammar.parse(source)?.1,
            None => Facts::default(),
        })
    }

    /// Extract manifest declarations even when the file is outside this grammar.
    fn manifest(&self, _path: &Path, _body: &str) -> Facts {
        Facts::default()
    }

    /// Resolve an observation. Ambiguity is retained by the graph instead of guessed.
    fn resolve(&self, context: &Resolve<'_>, link: &Link) -> Vec<Target> {
        match link.namespace {
            "local" => context.catalog.symbols(context.file, &link.target, None),
            "path" => {
                let path = context.catalog.location(context.file).path;
                path.parent()
                    .and_then(|base| context.file(&base.join(&link.target)))
                    .into_iter()
                    .map(Target::File)
                    .collect()
            }
            namespace => context.resources(Key(namespace, link.target.clone())),
        }
    }

    /// Detect test files whose naming conventions are language-specific.
    fn is_test(&self, _path: &Path) -> bool {
        false
    }
}

impl Grammar {
    /// Bind one concrete grammar to a query embedded by its language crate.
    pub const fn new(name: &'static str, language: Language, pattern: &'static str) -> Self {
        Self {
            name,
            language,
            pattern,
            query: OnceLock::new(),
        }
    }

    /// Parse once and map common captures into language-neutral observations.
    pub fn parse(&'static self, source: &str) -> Result<(Tree, Facts)> {
        let query = self
            .query
            .get_or_init(|| Query::new(&self.language, self.pattern))
            .as_ref()
            .map_err(|error| anyhow::anyhow!("{} query: {error}", self.name))?;
        let mut parser = Parser::new();
        parser.set_language(&self.language)?;
        let tree = parser
            .parse(source, None)
            .context("tree-sitter parsing cancelled")?;
        let mut cursor = QueryCursor::new();
        let mut matches = cursor.matches(query, tree.root_node(), source.as_bytes());
        let names = query.capture_names();
        let mut facts = Facts::default();
        while let Some(found) = matches.next() {
            let capture = |name| {
                found
                    .captures
                    .iter()
                    .find(|c| names[c.index as usize] == name)
                    .map(|c| c.node)
            };
            for item in found.captures {
                let name = names[item.index as usize];
                let site = Site::from_node(item.node);
                if let Some(kind) = name.strip_prefix("symbol.")
                    && let Some(symbol) = capture("name")
                {
                    facts.symbols.push(Symbol {
                        name: text(symbol, source).into(),
                        kind: kind.into(),
                        site,
                        owner: None,
                        keys: Vec::new(),
                        test: false,
                    });
                } else if name == "doc" {
                    facts.docs.push(Comment {
                        site,
                        owner: capture("owner").map(Site::from_node),
                    });
                } else if let Some(kind) = name.strip_prefix("span.") {
                    facts.spans.push(SyntaxSpan { kind, site });
                } else if let Some(kind) = name.strip_prefix("link.")
                    && let Some(target) = capture("target")
                {
                    let namespace = match kind {
                        "calls" | "references" => "local",
                        _ => "path",
                    };
                    facts.links.push(Link::new(
                        kind,
                        namespace,
                        text(target, source).into(),
                        site,
                        0.9,
                    ));
                }
            }
        }
        facts
            .symbols
            .sort_by_key(|s| (s.site.start, std::cmp::Reverse(s.site.end)));
        facts
            .symbols
            .dedup_by(|a, b| a.site == b.site && a.name == b.name);
        Ok((tree, facts))
    }
}

/// Borrow the committed spelling of a syntax node.
pub fn text<'a>(node: Node<'_>, source: &'a str) -> &'a str {
    Site::from_node(node).text(source)
}

/// Traverse named descendants without recursion into arbitrary source depth.
pub fn walk<'tree>(node: Node<'tree>, mut visit: impl FnMut(Node<'tree>)) {
    let mut cursor = node.walk();
    loop {
        if cursor.node().is_named() {
            visit(cursor.node());
        }
        if cursor.goto_first_child() {
            continue;
        }
        if cursor.node() == node {
            return;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() || cursor.node() == node {
                return;
            }
        }
    }
}

/// Parse a simple quoted literal with no escapes, interpolation, or path traversal side effects.
pub fn literal(raw: &str) -> Option<&str> {
    let first = *raw.as_bytes().first()?;
    if raw.len() < 2
        || !matches!(first, b'\'' | b'"' | b'\x60')
        || raw.as_bytes().last() != Some(&first)
    {
        return None;
    }
    let body = &raw[1..raw.len() - 1];
    (!body.contains(['\\', '\n', '\r']) && !body.contains(concat!("$", "{"))).then_some(body)
}
