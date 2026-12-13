//! Deterministic scoped endpoint matching and one-hop contract projection.

use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

use anyhow::Result;
use rayon::prelude::*;
use rusqlite::params;

use crate::{
    protocol::{Definition, Definitions, Direction, Endpoint, Input, ProtocolPlugin},
    redact::{Redactor, safe_identifier},
    reference::Lines,
};

use super::{Index, Node, Site, Writer, file_ref};

impl Definitions for Index<'_> {
    fn resolve(
        &self,
        file: usize,
        start: usize,
        line: usize,
        namespace: &'static str,
        target: &str,
    ) -> Vec<Definition> {
        use crate::language::{Catalog, Link, Resolve, Target};
        let Some(input) = self.files.get(file) else {
            return Vec::new();
        };
        let Some(plugin) = input.plugin else {
            return Vec::new();
        };
        let site = Site {
            start,
            end: start,
            lines: Lines {
                first: line,
                last: line,
            },
        };
        let owner = super::enclosing(&input.facts.symbols, &input.symbol_ends, site)
            .map(|i| &input.facts.symbols[i]);
        let context = Resolve {
            catalog: self,
            file,
            facts: &input.facts,
            owner,
        };
        let observation = Link::new("references", namespace, target.into(), site, 1.0);
        let mut definitions = Vec::new();
        for found in plugin.resolve(&context, &observation) {
            let Target::Node(id) = found else { continue };
            let Some(file) = self.target_file(found) else {
                continue;
            };
            let source = &self.files[file];
            if let Some(position) = source.symbols.iter().position(|&candidate| candidate == id) {
                let symbol = &source.facts.symbols[position];
                let definition = Definition {
                    file,
                    name: symbol.name.clone(),
                    line: symbol.site.lines.first,
                };
                if !definitions.contains(&definition) {
                    definitions.push(definition);
                }
            }
        }
        definitions
    }
}

struct Recorded {
    fact: Endpoint,
    endpoint: i64,
    owner: i64,
    evidence: String,
}

/// Per-file protocol observations, which depend on the snapshot files alone and so can be
/// detected while the graph is still being declared.
pub(super) struct Observed {
    /// Byte offsets of the line starts of each file.
    lines: Vec<Vec<usize>>,
    /// Endpoints extracted file by file, in file order.
    endpoints: Vec<Endpoint>,
}

/// Run every protocol's per-file extraction over the snapshot.
pub(super) fn observe(
    files: &[crate::source::SnapshotFile],
    primary: &[bool],
    plugins: &[&dyn ProtocolPlugin],
) -> Observed {
    if plugins.is_empty() {
        return Observed {
            lines: Vec::new(),
            endpoints: Vec::new(),
        };
    }
    let lines: Vec<Vec<_>> = files
        .par_iter()
        .map(|file| {
            std::iter::once(0)
                .chain(
                    file.body
                        .bytes()
                        .enumerate()
                        .filter_map(|(i, b)| (b == b'\n').then_some(i + 1)),
                )
                .collect()
        })
        .collect();
    let endpoints = files
        .par_iter()
        .zip(primary)
        .enumerate()
        .flat_map_iter(|(index, (file, &primary))| {
            let input = Input {
                file,
                index,
                primary,
                line_starts: &lines[index],
            };
            let mut found = Vec::new();
            for plugin in plugins {
                plugin.extract(input, &mut found);
            }
            found
        })
        .collect();
    Observed { lines, endpoints }
}

impl Index<'_> {
    /// Complete the extracted observations with each protocol's workspace-wide and
    /// definition-bound endpoints, in protocol order. This reads only finished declarations,
    /// so it can run while links and history are written.
    pub(super) fn protocol_endpoints(
        &self,
        plugins: &[&dyn ProtocolPlugin],
        observed: Observed,
    ) -> Vec<Endpoint> {
        let Observed {
            lines,
            mut endpoints,
        } = observed;
        if plugins.is_empty() {
            return endpoints;
        }
        let inputs: Vec<_> = self
            .files
            .iter()
            .enumerate()
            .map(|(index, file)| Input {
                file: file.file,
                index,
                primary: file.primary,
                line_starts: &lines[index],
            })
            .collect();
        for plugin in plugins {
            plugin.workspace(&inputs, &mut endpoints);
            plugin.bind(&inputs, self, &mut endpoints);
        }
        endpoints
    }

    /// Index detected observations and select only unambiguous providers.
    pub(super) fn contracts(
        &self,
        writer: &Writer<'_>,
        redactor: &Redactor,
        endpoints: Vec<Endpoint>,
    ) -> Result<()> {
        let mut specialized = HashMap::<(usize, usize, String), i64>::new();
        let mut handoffs = Vec::new();
        let mut written = Vec::new();
        let mut position_by_line = HashMap::<(usize, usize), usize>::new();
        let mut distinct = HashSet::new();
        for fact in endpoints {
            let Some(file) = self.files.get(fact.file) else {
                continue;
            };
            if fact.line == 0
                || fact
                    .key
                    .as_ref()
                    .is_some_and(|key| !safe_identifier(redactor, key))
                || !safe_identifier(redactor, &fact.rule)
                || !distinct.insert((
                    fact.file,
                    fact.protocol,
                    fact.direction.as_str(),
                    fact.line,
                    fact.key.clone(),
                    fact.namespace.clone(),
                ))
            {
                continue;
            }
            let position = position_by_line.entry((fact.file, fact.line)).or_insert(0);
            let ordinal = *position;
            *position += 1;
            let key = fact.key.as_deref();
            let evidence = file_ref(
                file.file,
                Some(Lines {
                    first: fact.line,
                    last: fact.line,
                }),
                None,
            );
            let owner = if fact.anchor {
                let reference = file_ref(
                    file.file,
                    Some(Lines {
                        first: fact.line,
                        last: fact.line,
                    }),
                    Some(600_000 + ordinal),
                );
                let id = writer.node(Node {
                    reference: &reference,
                    kind: "contract anchor",
                    file: Some(file.file),
                    language: file.language,
                    key,
                    title: key.unwrap_or(&fact.rule),
                    body: None,
                    role: Some("production"),
                    site: Some(Site {
                        start: 0,
                        end: 0,
                        lines: Lines {
                            first: fact.line,
                            last: fact.line,
                        },
                    }),
                })?;
                writer.edge(
                    self.owner_at(fact.file, fact.line),
                    id,
                    "defines",
                    1.0,
                    &evidence,
                )?;
                id
            } else {
                self.owner_at(fact.file, fact.line)
            };
            let reference = format!("{evidence}#{}", 700_000 + ordinal);
            let endpoint = writer.node(Node {
                reference: &reference,
                kind: "contract endpoint",
                file: Some(file.file),
                language: file.language,
                key,
                title: key.unwrap_or(&fact.rule),
                body: None,
                role: None,
                site: None,
            })?;
            writer.tx.prepare_cached("INSERT INTO endpoints(node_id,owner_id,protocol,namespace,key,role,evidence,unresolved_reason,resolution,rule)
                VALUES(?,?,?,?,?,?,?,?,?,?)")?.execute(params![endpoint,owner,fact.protocol,fact.namespace,key,
                    fact.direction.as_str(),evidence,key.is_none().then_some(fact.unresolved),key.is_none().then_some(fact.unresolved),fact.rule])?;
            writer.edge(
                owner,
                endpoint,
                if fact.direction == Direction::Provider {
                    "provides"
                } else {
                    "consumes"
                },
                fact.confidence,
                &evidence,
            )?;
            if fact.anchor
                && let Some(key) = &fact.key
            {
                specialized.insert((fact.file, fact.line, key.clone()), owner);
            }
            if let Some(hop) = fact
                .handoff
                .as_ref()
                .filter(|hop| self.files.get(hop.file).is_some())
            {
                handoffs.push((
                    owner,
                    hop.file,
                    hop.line,
                    hop.kind,
                    hop.selector.clone(),
                    fact.confidence,
                    evidence.clone(),
                ));
            }
            written.push(Recorded {
                fact,
                endpoint,
                owner,
                evidence,
            });
        }
        for (src, file, line, kind, selector, confidence, evidence) in handoffs {
            let at = &self.files[file];
            let proof = format!(
                "{evidence} → {}",
                file_ref(
                    at.file,
                    Some(Lines {
                        first: line,
                        last: line
                    }),
                    None
                )
            );
            let dst = selector
                .and_then(|key| specialized.get(&(file, line, key)).copied())
                .unwrap_or_else(|| self.owner_at(file, line));
            writer.edge(src, dst, kind, confidence, &proof)?;
        }
        let mut providers = HashMap::<(&str, &str), Vec<&Recorded>>::new();
        for rec in &written {
            if rec.fact.direction == Direction::Provider
                && let Some(key) = rec.fact.key.as_deref()
            {
                providers
                    .entry((rec.fact.protocol, key))
                    .or_default()
                    .push(rec);
            }
        }
        let mut matched = HashSet::new();
        for consumer in written
            .iter()
            .filter(|row| row.fact.direction == Direction::Consumer)
        {
            let Some(key) = consumer.fact.key.as_deref() else {
                continue;
            };
            let source = self.files[consumer.fact.file].file;
            let mut candidates: Vec<_> = providers
                .get(&(consumer.fact.protocol, key))
                .into_iter()
                .flatten()
                .copied()
                .filter(|provider| {
                    let target = &self.files[provider.fact.file];
                    let namespace = consumer.fact.namespace.as_deref();
                    target.node != 0
                        && (target.primary
                            || (target.file.repo == source.repo && target.file.rev == source.rev))
                        && namespace.is_none_or(|ns| provider.fact.namespace.as_deref() == Some(ns))
                })
                .collect();
            if candidates
                .iter()
                .any(|rec| self.files[rec.fact.file].file.rev == source.rev)
            {
                candidates.retain(|rec| self.files[rec.fact.file].file.rev == source.rev);
            }
            if consumer.fact.namespace.is_none()
                && candidates
                    .iter()
                    .any(|rec| self.files[rec.fact.file].file.repo == source.repo)
            {
                candidates.retain(|rec| self.files[rec.fact.file].file.repo == source.repo);
            }
            candidates.sort_by(|a, b| {
                b.fact
                    .confidence
                    .total_cmp(&a.fact.confidence)
                    .then(a.endpoint.cmp(&b.endpoint))
            });
            let reason = match candidates.as_slice() {
                [] => "no compatible provider",
                [top, ..]
                    if candidates.iter().skip(1).all(|other| {
                        other.owner == top.owner
                            || other.fact.confidence + 0.08 < top.fact.confidence
                            || other.fact.line == top.fact.line
                                && same_location(
                                    &self.files[top.fact.file],
                                    &self.files[other.fact.file],
                                )
                    }) =>
                {
                    let confidence = consumer.fact.confidence.min(top.fact.confidence);
                    let proof = format!(
                        "{} {} | {} [{}] → {} [{}]",
                        consumer.fact.protocol,
                        key,
                        consumer.evidence,
                        consumer.fact.rule,
                        top.evidence,
                        top.fact.rule
                    );
                    writer.edge(
                        consumer.endpoint,
                        top.endpoint,
                        "serves",
                        confidence,
                        &proof,
                    )?;
                    if consumer.owner != top.owner {
                        writer.tx.prepare_cached(
                        "INSERT INTO contract_hops(src,dst,protocol,key,confidence,evidence) VALUES(?,?,?,?,?,?)
                         ON CONFLICT(src,dst,protocol,key) DO UPDATE SET confidence=excluded.confidence,evidence=excluded.evidence
                         WHERE excluded.confidence>contract_hops.confidence")?
                        .execute(params![consumer.owner,top.owner,consumer.fact.protocol,key,confidence,proof])?;
                    }
                    if let Some(relation) = consumer.fact.relation {
                        let (src, dst) = if relation == "configures" {
                            (top.owner, consumer.owner)
                        } else {
                            (consumer.owner, top.owner)
                        };
                        writer.edge(src, dst, relation, confidence, &proof)?;
                    }
                    matched.insert(top.endpoint);
                    for provider in candidates
                        .iter()
                        .copied()
                        .filter(|p| p.owner == top.owner && p.endpoint != top.endpoint)
                    {
                        let confidence = consumer.fact.confidence.min(provider.fact.confidence);
                        let proof = format!(
                            "{} {} | {} [{}] → {} [{}]",
                            consumer.fact.protocol,
                            key,
                            consumer.evidence,
                            consumer.fact.rule,
                            provider.evidence,
                            provider.fact.rule
                        );
                        writer.edge(
                            consumer.endpoint,
                            provider.endpoint,
                            "serves",
                            confidence,
                            &proof,
                        )?;
                        matched.insert(provider.endpoint);
                    }
                    continue;
                }
                _ => "ambiguous providers",
            };
            writer
                .tx
                .prepare_cached("UPDATE endpoints SET resolution=? WHERE node_id=?")?
                .execute(params![reason, consumer.endpoint])?;
        }
        for provider in written
            .iter()
            .filter(|row| row.fact.direction == Direction::Provider && row.fact.key.is_some())
        {
            if !matched.contains(&provider.endpoint) {
                writer
                    .tx
                    .prepare_cached(
                        "UPDATE endpoints SET resolution='no matched consumer' WHERE node_id=?",
                    )?
                    .execute([provider.endpoint])?;
            }
        }
        Ok(())
    }

    /// Map an evidence line to the tightest declared symbol, or the containing file.
    fn owner_at(&self, index: usize, line: usize) -> i64 {
        let file = &self.files[index];
        file.facts
            .symbols
            .iter()
            .zip(&file.symbols)
            .filter(|(s, _)| s.site.lines.first <= line && line <= s.site.lines.last)
            .min_by_key(|(s, _)| s.site.end - s.site.start)
            .map_or(file.node, |(_, id)| *id)
    }
}

/// Multiple declarations in one manifest or migration represent the same file boundary.
fn same_location(a: &super::File<'_>, b: &super::File<'_>) -> bool {
    a.file.repo == b.file.repo
        && a.file.rev == b.file.rev
        && Path::new(&a.file.path) == Path::new(&b.file.path)
}
