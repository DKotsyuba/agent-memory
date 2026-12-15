//! Reuse file-local language facts without reusing graph identities or resolutions.

use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::Read,
    path::Path,
    sync::Arc,
};

use anyhow::Result;
use rayon::prelude::*;
use rusqlite::{OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::index::Analysis;
use crate::{
    language::{Comment, Facts, Key, LanguagePlugin, Link, Site, Symbol, SyntaxSpan},
    source::SnapshotFile,
};

type CacheKey = [u8; 32];

const MAX_PAYLOAD_BYTES: usize = 2 * 1024 * 1024;
const MAX_CACHE_BYTES: usize = 64 * 1024 * 1024;

/// Scope facts to the linked parser code, registry order, and wire format. On Linux,
/// opening the procfs link identifies the running binary even across an atomic upgrade.
pub(super) fn namespace(languages: &[&dyn LanguagePlugin]) -> Result<CacheKey> {
    #[cfg(target_os = "linux")]
    let executable = std::path::PathBuf::from("/proc/self/exe");
    #[cfg(not(target_os = "linux"))]
    let executable = std::env::current_exe()?;
    let mut executable = File::open(executable)?;
    let mut hash = Sha256::new();
    hash.update(b"agent-memory/graph-file-facts/v1\0");
    for language in languages {
        hash.update(language.parser_id().as_bytes());
        hash.update([0]);
    }
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let read = executable.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
    }
    Ok(hash.finalize().into())
}

pub(super) struct CachedInput {
    pub(super) key: CacheKey,
    pub(super) payload: Option<Arc<[u8]>>,
}

/// Read only entries used by this build, with a cap on transient input bytes.
pub(super) fn read(
    tx: &Transaction<'_>,
    files: &[SnapshotFile],
    namespace: CacheKey,
) -> Result<Vec<CachedInput>> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS main.graph_file_facts(
             key BLOB NOT NULL UNIQUE CHECK(length(key)=32),
             payload BLOB NOT NULL
         ) STRICT;",
    )?;
    let keys: Vec<CacheKey> = files
        .par_iter()
        .map(|file| {
            Sha256::new()
                .chain_update(namespace)
                .chain_update(file.path.len().to_le_bytes())
                .chain_update(&file.path)
                .chain_update(&file.body)
                .finalize()
                .into()
        })
        .collect();
    let mut get =
        tx.prepare("SELECT payload FROM main.graph_file_facts WHERE key=? AND length(payload)<=?")?;
    let mut left = MAX_CACHE_BYTES;
    // Identical files in linked checkouts share one allocation and one budget charge.
    let mut seen = HashMap::<CacheKey, Option<Arc<[u8]>>>::new();
    keys.into_iter()
        .map(|key| {
            if let Some(payload) = seen.get(&key) {
                return Ok(CachedInput {
                    key,
                    payload: payload.clone(),
                });
            }
            let payload: Option<Arc<[u8]>> = get
                .query_row(params![key, left.min(MAX_PAYLOAD_BYTES) as i64], |row| {
                    let value = row.get_ref(0)?;
                    match value {
                        rusqlite::types::ValueRef::Blob(bytes) => Ok(Arc::from(bytes)),
                        _ => Err(rusqlite::Error::InvalidColumnType(
                            0,
                            "payload".into(),
                            value.data_type(),
                        )),
                    }
                })
                .optional()?;
            left -= payload.as_deref().map_or(0, <[u8]>::len);
            seen.insert(key, payload.clone());
            Ok(CachedInput { key, payload })
        })
        .collect()
}

/// Retain only admitted facts from this snapshot and cap the persistent footprint.
/// The surrounding index transaction also rolls back these writes on a failed build.
pub(super) fn save(
    tx: &Transaction<'_>,
    inputs: &[CachedInput],
    parsed: &[(Analysis<'_>, bool)],
    languages: &[&dyn LanguagePlugin],
) -> Result<()> {
    let mut used = HashSet::with_capacity(inputs.len());
    let mut left = MAX_CACHE_BYTES;
    let mut upsert = tx.prepare(
        "INSERT INTO main.graph_file_facts VALUES(?,?)
         ON CONFLICT(key) DO UPDATE SET payload=excluded.payload",
    )?;
    for (input, (analysis, hit)) in inputs.iter().zip(parsed) {
        if used.contains(&input.key) || left == 0 {
            continue;
        }
        let write = if *hit {
            None
        } else {
            let Some(payload) = encode(analysis, languages) else {
                continue;
            };
            Some(payload)
        };
        let size = write
            .as_deref()
            .or(input.payload.as_deref())
            .map_or(0, <[u8]>::len);
        if size > left {
            continue;
        }
        left -= size;
        used.insert(input.key);
        if let Some(payload) = write {
            upsert.execute(params![input.key, payload])?;
        }
    }
    let obsolete: Vec<_> = {
        let mut query = tx.prepare("SELECT key FROM main.graph_file_facts")?;
        let keys = query.query_map([], |row| row.get::<_, CacheKey>(0))?;
        let mut obsolete = Vec::new();
        for key in keys {
            let key = key?;
            if !used.contains(&key) {
                obsolete.push(key);
            }
        }
        obsolete
    };
    let mut delete = tx.prepare("DELETE FROM main.graph_file_facts WHERE key=?")?;
    for key in obsolete {
        delete.execute([key])?;
    }
    Ok(())
}

// Only known, linked labels can be restored as static strings. A plug-in with a
// new label still indexes normally and its file remains a cache miss.
const LABELS: &[&str] = &[
    "calls",
    "cargo-package",
    "css-keyframes",
    "css-property",
    "css-selector",
    "depends_on",
    "deserializes",
    "documents",
    "dom-class",
    "dom-id",
    "dynamic-class",
    "error",
    "expands",
    "go-import",
    "go-local",
    "go-module",
    "go-qualified",
    "go-receiver",
    "guard",
    "html-path",
    "i18n-label",
    "implements",
    "imports",
    "js-call",
    "js-module",
    "js-package",
    "local",
    "match-arm",
    "path",
    "python-import",
    "python-package",
    "references",
    "return",
    "rust-field",
    "rust-field-owner",
    "rust-macro",
    "rust-method",
    "rust-mod",
    "rust-symbol",
    "rust-use",
    "rust-wire-type",
    "selector-prefix",
    "serializes",
    "sql",
    "styles",
];

fn tag(label: &str) -> Option<usize> {
    LABELS.binary_search(&label).ok()
}

fn label(tag: usize) -> Option<&'static str> {
    LABELS.get(tag).copied()
}

#[derive(Serialize, Deserialize)]
struct WireAnalysis(Option<WireFacts>, Vec<(usize, WireFacts)>);

#[derive(Serialize, Deserialize)]
struct WireFacts(
    Vec<WireSymbol>,
    Vec<(Site, Option<Site>)>,
    Vec<WireLink>,
    Vec<(usize, Site)>,
);

#[derive(Serialize, Deserialize)]
struct WireSymbol(
    String,
    String,
    Site,
    Option<String>,
    Vec<(usize, String)>,
    bool,
);

#[derive(Serialize, Deserialize)]
struct WireLink(
    usize,
    String,
    Site,
    usize,
    u64,
    bool,
    Option<String>,
    Option<String>,
);

impl WireFacts {
    fn encode(facts: &Facts) -> Option<Self> {
        Some(Self(
            facts
                .symbols
                .iter()
                .map(|symbol| {
                    let keys = symbol
                        .keys
                        .iter()
                        .map(|Key(kind, value)| Some((tag(kind)?, value.clone())))
                        .collect::<Option<_>>()?;
                    Some(WireSymbol(
                        symbol.name.clone(),
                        symbol.kind.clone(),
                        symbol.site,
                        symbol.owner.clone(),
                        keys,
                        symbol.test,
                    ))
                })
                .collect::<Option<_>>()?,
            facts.docs.iter().map(|doc| (doc.site, doc.owner)).collect(),
            facts
                .links
                .iter()
                .map(|link| {
                    Some(WireLink(
                        tag(link.kind)?,
                        link.target.clone(),
                        link.site,
                        tag(link.namespace)?,
                        link.confidence.to_bits(),
                        link.reverse,
                        link.alias.clone(),
                        link.hint.clone(),
                    ))
                })
                .collect::<Option<_>>()?,
            facts
                .spans
                .iter()
                .map(|span| Some((tag(span.kind)?, span.site)))
                .collect::<Option<_>>()?,
        ))
    }

    fn decode(self) -> Option<Facts> {
        Some(Facts {
            symbols: self
                .0
                .into_iter()
                .map(|WireSymbol(name, kind, site, owner, keys, test)| {
                    let keys = keys
                        .into_iter()
                        .map(|(kind, value)| Some(Key(label(kind)?, value)))
                        .collect::<Option<_>>()?;
                    Some(Symbol {
                        name,
                        kind,
                        site,
                        owner,
                        keys,
                        test,
                    })
                })
                .collect::<Option<_>>()?,
            docs: self
                .1
                .into_iter()
                .map(|(site, owner)| Comment { site, owner })
                .collect(),
            links: self
                .2
                .into_iter()
                .map(
                    |WireLink(kind, target, site, namespace, confidence, reverse, alias, hint)| {
                        Some(Link {
                            kind: label(kind)?,
                            target,
                            site,
                            namespace: label(namespace)?,
                            confidence: f64::from_bits(confidence),
                            reverse,
                            alias,
                            hint,
                        })
                    },
                )
                .collect::<Option<_>>()?,
            spans: self
                .3
                .into_iter()
                .map(|(kind, site)| {
                    Some(SyntaxSpan {
                        kind: label(kind)?,
                        site,
                    })
                })
                .collect::<Option<_>>()?,
        })
    }
}

/// Encode only observations with a grammar or manifest, where there is parser work to reuse.
pub(super) fn encode(
    analysis: &Analysis<'_>,
    languages: &[&dyn LanguagePlugin],
) -> Option<Vec<u8>> {
    let (plugin, _, facts, extras) = analysis;
    let primary = if plugin.is_some() {
        Some(WireFacts::encode(facts)?)
    } else if extras.is_empty() {
        return None;
    } else {
        None
    };
    let extras = extras
        .iter()
        .map(|(plugin, facts)| {
            let index = languages
                .iter()
                .position(|candidate| std::ptr::eq(*candidate, *plugin))?;
            Some((index, WireFacts::encode(facts)?))
        })
        .collect::<Option<_>>()?;
    let payload = serde_json::to_vec(&WireAnalysis(primary, extras)).ok()?;
    (payload.len() <= MAX_PAYLOAD_BYTES).then_some(payload)
}

pub(super) fn decode<'a>(
    payload: &[u8],
    path: &Path,
    languages: &'a [&'a dyn LanguagePlugin],
) -> Option<Analysis<'a>> {
    let WireAnalysis(primary, extras) = serde_json::from_slice(payload).ok()?;
    let (plugin, language, facts) = if let Some(facts) = primary {
        let (plugin, grammar) = languages
            .iter()
            .find_map(|plugin| plugin.grammar(path).map(|grammar| (*plugin, grammar)))?;
        (Some(plugin), Some(grammar.name), facts.decode()?)
    } else {
        (None, None, Facts::default())
    };
    let extras = extras
        .into_iter()
        .map(|(index, facts)| Some((*languages.get(index)?, facts.decode()?)))
        .collect::<Option<_>>()?;
    Some((plugin, language, facts, extras))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{classify::FileKind, language::Grammar, reference::Lines};

    struct Manifest;

    impl LanguagePlugin for Manifest {
        fn grammar(&self, _: &Path) -> Option<&'static Grammar> {
            None
        }
    }

    /// Check exact path and body keys, parser invalidation, and candidate pruning.
    #[test]
    fn reuses_exact_file_facts_and_prunes_previous_inputs() -> Result<()> {
        let plugin = Manifest;
        let languages: &[&dyn LanguagePlugin] = &[&plugin];
        let site = Site {
            start: 0,
            end: 1,
            lines: Lines { first: 1, last: 1 },
        };
        let mut link = Link::new("depends_on", "cargo-package", "demo".into(), site, 0.96);
        link.reverse = true;
        link.alias = Some("fixture".into());
        link.hint = Some("lib".into());
        let manifest = Facts {
            symbols: vec![Symbol {
                name: "fixture".into(),
                kind: "package".into(),
                site,
                owner: Some("example".into()),
                keys: vec![Key("cargo-package", "fixture".into())],
                test: true,
            }],
            docs: vec![Comment {
                site,
                owner: Some(site),
            }],
            spans: vec![SyntaxSpan {
                kind: "guard",
                site,
            }],
            links: vec![link],
        };
        let analysis = (None, None, Facts::default(), vec![(languages[0], manifest)]);
        let mut conn = rusqlite::Connection::open_in_memory()?;
        let tx = conn.transaction()?;
        let file = |rev: &str, path: &str, body: &str| SnapshotFile {
            repo: "fixture".into(),
            rev: rev.into(),
            path: path.into(),
            kind: FileKind::Config,
            body: body.into(),
        };
        let initial = [file("first", "Cargo.toml", "fixture")];
        let inputs = read(&tx, &initial, [1; 32])?;
        assert!(inputs[0].payload.is_none());
        save(&tx, &inputs, &[(analysis, false)], languages)?;

        let repeated = [
            file("first", "Cargo.toml", "fixture"),
            file("second", "Cargo.toml", "fixture"),
        ];
        let cached = read(&tx, &repeated, [1; 32])?;
        assert!(
            matches!((&cached[0].payload,&cached[1].payload),(Some(a),Some(b)) if std::sync::Arc::ptr_eq(a,b))
        );
        let candidate = [
            file("next", "Cargo.toml", "fixture"),
            file("next", "sub/Cargo.toml", "fixture"),
            file("next", "Cargo.toml", "edited"),
        ];
        let inputs = read(&tx, &candidate, [1; 32])?;
        assert!(inputs[1..].iter().all(|input| input.payload.is_none()));
        let payload = inputs[0]
            .payload
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("missing cache hit"))?;
        let decoded = decode(payload, Path::new("Cargo.toml"), languages)
            .ok_or_else(|| anyhow::anyhow!("invalid cache hit"))?;
        assert_eq!(
            decoded.3[0].1.links[0].confidence.to_bits(),
            0.96_f64.to_bits()
        );
        assert_eq!(encode(&decoded, languages).as_deref(), Some(payload));

        let changed_scope = read(&tx, &initial, [2; 32])?;
        assert!(changed_scope[0].payload.is_none());
        save(&tx, &changed_scope, &[(decoded, false)], languages)?;
        assert!(read(&tx, &initial, [1; 32])?[0].payload.is_none());
        Ok(())
    }
}
