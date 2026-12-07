//! Workspace-configured classification of repository-relative Git paths.

use anyhow::{Result, bail};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use serde::{Deserialize, Serialize};

/// Searchable file categories present in a repository snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    /// Documentation.
    Doc,
    /// Source or script text.
    Code,
    /// Configuration files.
    Config,
    /// SQL migrations.
    Migration,
    /// Schema or contract files.
    Schema,
}

impl FileKind {
    /// Stable SQLite spelling for each file category.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Doc => "doc",
            Self::Code => "code",
            Self::Config => "config",
            Self::Migration => "migration",
            Self::Schema => "schema",
        }
    }
}

/// Globs configured in `.agent-memory/config.toml`, independently replaceable by category.
#[derive(Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FileRules {
    /// Documentation patterns.
    pub docs: Vec<String>,
    /// Code and script patterns.
    pub code: Vec<String>,
    /// Configuration patterns.
    pub config: Vec<String>,
    /// Migration patterns.
    pub migrations: Vec<String>,
    /// Schema patterns.
    pub schemas: Vec<String>,
    /// Patterns excluded ahead of all file kinds.
    pub skip: Vec<String>,
}

impl Default for FileRules {
    fn default() -> Self {
        Self {
            docs: vec!["**/*.md".into()],
            code: vec!["**/*.{rs,ts,tsx,js,mjs,cjs,jsx,py,go,c,h,cpp,hpp,sh,bash,sql,html,htm,jinja,jinja2,hbs,css,scss,svelte,vue,ps1}".into(),
                "**/{Makefile,Dockerfile}".into()],
            config: vec!["**/*.{toml,json,yml,yaml,service,conf,ini}".into(), "**/go.mod".into()],
            migrations: vec!["**/migrations/**/*.sql".into(), "**/migration/**/*.sql".into()],
            schemas: vec!["**/schemas/**/*.{json,yml,yaml,sql}".into(), "**/*.schema.json".into()],
            skip: vec![
                "**/{generated,fixture,fixtures,dist,coverage,node_modules,vendor,vendored,target,testdata,snapshot,snapshots,__snapshots__,.family,.venv}/**".into(),
                "**/*.{lock,png,pdf,jpg,gif,svg,woff2}".into(),
                "**/{package-lock.json,npm-shrinkwrap.json,pnpm-lock.yaml,bun.lockb}".into(),
            ],
        }
    }
}

/// Compiled classifiers. Skip wins, then schema, migration, docs, config, and code.
#[derive(Debug)]
pub struct Classifier {
    skip: GlobSet,
    kinds: [(FileKind, GlobSet); 5],
}

impl Classifier {
    /// Validate and compile all categories once for the workspace.
    pub fn new(rules: &FileRules) -> Result<Self> {
        Ok(Self {
            skip: compile("skip", &rules.skip)?,
            kinds: [
                (FileKind::Schema, compile("schemas", &rules.schemas)?),
                (
                    FileKind::Migration,
                    compile("migrations", &rules.migrations)?,
                ),
                (FileKind::Doc, compile("docs", &rules.docs)?),
                (FileKind::Config, compile("config", &rules.config)?),
                (FileKind::Code, compile("code", &rules.code)?),
            ],
        })
    }

    /// Classify a tracked path unless it is excluded or matches no configured kind.
    pub fn kind(&self, path: &str) -> Option<FileKind> {
        if self.skip.is_match(path) {
            return None;
        }
        self.kinds
            .iter()
            .find_map(|(kind, set)| set.is_match(path).then_some(*kind))
    }
}

/// Compile slash-separated, case-insensitive globs without exposing user values on errors.
fn compile(category: &str, patterns: &[String]) -> Result<GlobSet> {
    let mut set = GlobSetBuilder::new();
    for (index, pattern) in patterns.iter().enumerate() {
        let Ok(glob) = GlobBuilder::new(pattern)
            .literal_separator(true)
            .case_insensitive(true)
            .build()
        else {
            bail!(
                "invalid files.{category} glob at list position {}",
                index + 1
            );
        };
        set.add(glob);
    }
    Ok(set.build()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Cover default path precedence and per-workspace replacement of a language set.
    #[test]
    fn path_rules() -> Result<()> {
        let classifier = Classifier::new(&FileRules::default())?;
        for (path, want) in [
            ("README.md", FileKind::Doc),
            ("docs/PROJECT.MD", FileKind::Doc),
            ("cmd/main.go", FileKind::Code),
            ("web/app.js", FileKind::Code),
            ("config/service.yaml", FileKind::Config),
            ("package.json", FileKind::Config),
            ("db/migrations/revision/01.sql", FileKind::Migration),
            ("db/migrations/02.sql", FileKind::Migration),
            ("schemas/contracts/result.json", FileKind::Schema),
        ] {
            assert_eq!(classifier.kind(path), Some(want), "{path}");
        }
        for path in [
            "dist/README.md",
            "crates/test/fixtures/example.go",
            "vendor/module/Cargo.toml",
            "web/pnpm-lock.yaml",
            "Cargo.lock",
            "README",
        ] {
            assert_eq!(classifier.kind(path), None, "{path}");
        }
        let custom = FileRules {
            docs: vec!["**/*.rst".into()],
            ..FileRules::default()
        };
        assert_eq!(
            Classifier::new(&custom)?.kind("docs/usage.rst"),
            Some(FileKind::Doc)
        );
        assert_eq!(Classifier::new(&custom)?.kind("README.md"), None);
        Ok(())
    }
}
