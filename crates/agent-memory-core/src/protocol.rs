//! Evidence contract for independently registered protocol indexers.

use crate::source::SnapshotFile;

/// The side of a producer-consumer contract.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Direction {
    /// Declares or implements a contract.
    Provider,
    /// Invokes or reads a contract.
    Consumer,
}
impl Direction {
    /// Stable role in SQLite.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Provider => "provider",
            Self::Consumer => "consumer",
        }
    }
}

/// One protocol observation at an immutable workspace location.
#[derive(Debug)]
pub struct Endpoint {
    /// Index into the workspace's file slice.
    pub file: usize,
    /// Related provider or consumer's protocol namespace.
    pub protocol: &'static str,
    /// Provider or consumer.
    pub direction: Direction,
    /// Normalized key when statically known.
    pub key: Option<String>,
    /// Explicit service boundary or repository when known.
    pub namespace: Option<String>,
    /// Exact one-based source line.
    pub line: usize,
    /// Match evidence or the derivation rule.
    pub rule: String,
    /// Reason when the key itself could not be determined.
    pub unresolved: &'static str,
    /// Static evidence quality in (0, 1].
    pub confidence: f64,
    /// Optional domain-specific direct edge in addition to the contract.
    pub relation: Option<&'static str>,
    /// Place the endpoint under its own visible source anchor.
    pub anchor: bool,
    /// Proven dispatch or adapter destination.
    pub handoff: Option<Handoff>,
}

/// A source-backed step within a provider adapter or dispatcher.
#[derive(Debug)]
pub struct Handoff {
    /// Index into the same snapshot file slice.
    pub file: usize,
    /// One-based target line.
    pub line: usize,
    /// Optional key selecting a dedicated target endpoint at the handoff line.
    pub selector: Option<String>,
    /// Edge kind such as calls or translates.
    pub kind: &'static str,
}

impl Endpoint {
    /// Record a known key or an unresolved site with its originating rule.
    pub fn new(
        file: usize,
        protocol: &'static str,
        direction: Direction,
        line: usize,
        key: Option<String>,
        rule: impl Into<String>,
    ) -> Self {
        Self {
            file,
            protocol,
            direction,
            key,
            namespace: None,
            line,
            rule: rule.into(),
            unresolved: "dynamic key",
            confidence: 0.9,
            relation: None,
            anchor: false,
            handoff: None,
        }
    }

    /// Keep a lookup inside a specific service boundary.
    pub fn scoped(mut self, namespace: impl Into<String>) -> Self {
        self.namespace = Some(namespace.into());
        self
    }
}

/// A file and its main/worktree provenance visible to a protocol detector.
#[derive(Clone, Copy)]
pub struct Input<'a> {
    /// Redacted committed file.
    pub file: &'a SnapshotFile,
    /// Index for emitted observations and handoffs.
    pub index: usize,
    /// Whether this file is on the primary snapshot.
    pub primary: bool,
    /// Byte offsets of source line starts.
    pub line_starts: &'a [usize],
}

impl Input<'_> {
    /// Find a one-based line from a byte offset.
    pub fn line(self, offset: usize) -> usize {
        self.line_starts
            .partition_point(|start| *start <= offset)
            .max(1)
    }
}

/// A definition identified by the registered source-language resolver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Definition {
    /// File index in the immutable workspace.
    pub file: usize,
    /// Definition name.
    pub name: String,
    /// First source line.
    pub line: usize,
}

/// Resolve a static language observation without interpreting protocol keys.
pub trait Definitions {
    /// Find a definition at a reference site, including imported aliases.
    fn resolve(
        &self,
        file: usize,
        start: usize,
        line: usize,
        namespace: &'static str,
        target: &str,
    ) -> Vec<Definition>;
}

/// Protocol-specific extraction with optional static cross-file binding.
pub trait ProtocolPlugin: Sync {
    /// Detect endpoints in one committed file.
    fn extract(&self, input: Input<'_>, out: &mut Vec<Endpoint>);
    /// Resolve constructs whose source evidence spans several snapshot files.
    fn workspace(&self, _files: &[Input<'_>], _out: &mut Vec<Endpoint>) {}
    /// Bind protocol observations that need source-language definition evidence. The
    /// definitions are shared, so per-file work may run in parallel with [`per_file`].
    fn bind(
        &self,
        _files: &[Input<'_>],
        _definitions: &(dyn Definitions + Sync),
        _out: &mut Vec<Endpoint>,
    ) {
    }
}

/// Run `work` on every file that `keep` selects, in parallel, and return the observations
/// in file order, as a sequential loop over the same files would.
pub fn per_file<'a>(
    files: &[Input<'a>],
    keep: impl Fn(Input<'a>) -> bool,
    work: impl Fn(Input<'a>) -> Vec<Endpoint> + Sync + Send,
) -> Vec<Endpoint> {
    use rayon::prelude::*;
    let selected: Vec<_> = files.iter().copied().filter(|input| keep(*input)).collect();
    selected
        .into_par_iter()
        .map(work)
        .collect::<Vec<_>>()
        .into_iter()
        .flatten()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{classify::FileKind, source::SnapshotFile};

    /// Parallel per-file work returns the selected files' observations in file order.
    #[test]
    fn per_file_keeps_file_order() {
        let files: Vec<_> = (0..40)
            .map(|at| SnapshotFile {
                repo: "repo".into(),
                rev: "rev".into(),
                path: format!("src/{at}.rs"),
                kind: FileKind::Code,
                body: "x".repeat(at * 97 % 13),
            })
            .collect();
        let lines = [0];
        let inputs: Vec<_> = files
            .iter()
            .enumerate()
            .map(|(index, file)| Input {
                file,
                index,
                primary: true,
                line_starts: &lines,
            })
            .collect();
        let found = per_file(
            &inputs,
            |input| input.index % 3 != 0,
            |input| {
                (1..=2)
                    .map(|line| {
                        Endpoint::new(input.index, "test", Direction::Provider, line, None, "rule")
                    })
                    .collect()
            },
        );
        let order: Vec<_> = found.iter().map(|e| (e.file, e.line)).collect();
        let expected: Vec<_> = (0..40)
            .filter(|at| at % 3 != 0)
            .flat_map(|at| [(at, 1), (at, 2)])
            .collect();
        assert_eq!(order, expected);
    }
}
