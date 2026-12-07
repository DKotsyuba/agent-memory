//! Python declarations, simple calls, and package imports.

use agent_memory_core::{
    language::{
        Facts, Grammar, Key, LanguagePlugin, Link, Resolve, Site, Symbol, SyntaxSpan, Target,
        normalize, text, walk,
    },
    reference::Lines,
};
use anyhow::Result;
use std::{
    path::{Path, PathBuf},
    sync::LazyLock,
};

static PY: LazyLock<Grammar> = LazyLock::new(|| {
    Grammar::new(
        "python",
        tree_sitter_python::LANGUAGE.into(),
        include_str!("python.scm"),
    )
});

/// Registry entry for Python and Python project manifests.
pub struct Python;

impl LanguagePlugin for Python {
    fn grammar(&self, path: &Path) -> Option<&'static Grammar> {
        (path.extension().and_then(|p| p.to_str()) == Some("py")).then_some(&PY)
    }

    fn analyze(&self, _path: &Path, source: &str) -> Result<Facts> {
        let (tree, mut facts) = PY.parse(source)?;
        for link in &mut facts.links {
            if link.kind == "imports" {
                link.namespace = "python-import";
            }
            if let Some(name) = link.target.strip_prefix("self.") {
                link.target = name.into();
            }
        }
        for symbol in &mut facts.symbols {
            symbol.test = symbol.name.starts_with("test_");
        }
        walk(tree.root_node(), |node| {
            if node.kind() == "string" {
                let value = text(node, source)
                    .trim_start_matches(['r', 'f', '\'', '"'])
                    .trim_start()
                    .to_ascii_uppercase();
                if ["SELECT ", "INSERT ", "UPDATE ", "DELETE ", "WITH "]
                    .iter()
                    .any(|prefix| value.starts_with(prefix))
                {
                    facts.spans.push(SyntaxSpan {
                        kind: "sql",
                        site: Site::from_node(node),
                    });
                }
            }
        });
        Ok(facts)
    }

    fn manifest(&self, path: &Path, body: &str) -> Facts {
        if path.file_name().and_then(|p| p.to_str()) != Some("pyproject.toml") {
            return Facts::default();
        }
        let Ok(data) = body.parse::<toml::Value>() else {
            return Facts::default();
        };
        let Some(project) = data.get("project") else {
            return Facts::default();
        };
        let Some(name) = project.get("name").and_then(toml::Value::as_str) else {
            return Facts::default();
        };
        let site = Site {
            start: 0,
            end: 0,
            lines: Lines { first: 1, last: 1 },
        };
        let mut facts = Facts::default();
        facts.symbols.push(Symbol {
            name: name.into(),
            kind: "package".into(),
            site,
            owner: None,
            keys: vec![Key("python-package", name.replace('-', "_"))],
            test: false,
        });
        if let Some(values) = project.get("dependencies").and_then(toml::Value::as_array) {
            for value in values.iter().filter_map(toml::Value::as_str) {
                let target = value
                    .split(|ch: char| !ch.is_alphanumeric() && !matches!(ch, '-' | '_' | '.'))
                    .next()
                    .unwrap_or_default();
                if !target.is_empty() {
                    facts.links.push(Link::new(
                        "depends_on",
                        "python-package",
                        target.replace('-', "_"),
                        site,
                        1.0,
                    ));
                }
            }
        }
        facts
    }

    fn resolve(&self, cx: &Resolve<'_>, link: &Link) -> Vec<Target> {
        match link.namespace {
            "python-import" => module(cx, &link.target)
                .into_iter()
                .map(Target::File)
                .collect(),
            "local" => cx.catalog.symbols(cx.file, &link.target, None),
            _ => cx.resources(Key(link.namespace, link.target.clone())),
        }
    }

    fn is_test(&self, path: &Path) -> bool {
        path.file_name()
            .and_then(|p| p.to_str())
            .is_some_and(|name| name.starts_with("test_") || name.ends_with("_test.py"))
    }
}

/// Resolve relative imports, local source roots, and packages indexed in the workspace.
fn module(cx: &Resolve<'_>, value: &str) -> Option<usize> {
    let here = cx.catalog.location(cx.file);
    let parent = here.path.parent()?;
    let relative = value.bytes().take_while(|b| *b == b'.').count();
    let target = value[relative..].replace('.', "/");
    if relative > 0 {
        let directory = parent.ancestors().nth(relative - 1)?;
        return python_file(cx, here.repo, here.rev, &directory.join(target));
    }
    let root = cx
        .manifest("pyproject.toml")
        .map(|id| cx.catalog.location(id).path)
        .and_then(Path::parent)
        .unwrap_or(Path::new(""));
    for base in [parent.to_owned(), root.join("src"), root.to_owned()] {
        if let Some(file) = python_file(cx, here.repo, here.rev, &base.join(&target)) {
            return Some(file);
        }
    }
    let package = value.split('.').next()?;
    let targets = cx.resources(Key("python-package", package.into()));
    let [target_node] = targets.as_slice() else {
        return None;
    };
    let location = cx.catalog.location(cx.catalog.target_file(*target_node)?);
    let root = location.path.parent()?;
    python_file(
        cx,
        location.repo,
        location.rev,
        &root.join("src").join(&target),
    )
    .or_else(|| python_file(cx, location.repo, location.rev, &root.join(target)))
}

/// Try the conventional module file and package initializer.
fn python_file(cx: &Resolve<'_>, repo: &str, rev: &str, raw: &Path) -> Option<usize> {
    let path = normalize(raw);
    let mut candidates = vec![path.join("__init__.py")];
    if path.file_name().is_some() {
        candidates.insert(0, PathBuf::from(format!("{}.py", path.to_str()?)));
    }
    candidates
        .into_iter()
        .find_map(|candidate| cx.catalog.file(repo, rev, &candidate))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Capture Python docstrings, relative imports, and evidence spans.
    #[test]
    fn python_observations() -> Result<()> {
        let source = "from .package import factory\n\ndef test_read():\n    \"\"\"Checks the helper.\"\"\"\n    if allowed:\n        return factory()\n";
        let facts = Python.analyze(Path::new("pkg/test_read.py"), source)?;
        assert!(
            facts
                .links
                .iter()
                .any(|l| l.kind == "imports" && l.target == ".package")
        );
        assert!(facts.docs.iter().any(|d| d.owner.is_some()));
        assert!(
            facts
                .symbols
                .iter()
                .any(|s| s.name == "test_read" && s.test)
        );
        assert!(
            facts
                .spans
                .iter()
                .any(|s| s.kind == "guard" && s.site.text(source).contains("factory()"))
        );
        Ok(())
    }
}
