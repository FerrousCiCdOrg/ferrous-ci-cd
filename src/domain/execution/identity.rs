//! Source, definition and engine identity of a local run (spec 08,
//! "Identity").
//!
//! The digests are `sha256:<hex>` strings. Computing the source digest needs
//! the filesystem and Git, so the domain only fixes its canonical form
//! ([`SourceDigestBuilder`]); the workspace inspector in infrastructure walks
//! the tree and feeds it.

use crate::domain::value_objects::pipeline_config::PipelineConfig;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// `plan_semantics` of this engine (spec 08, "Definition and graph
/// identity"): incremented whenever a rule of the contract changes what a
/// plan or run means.
pub const PLAN_SEMANTICS: u32 = 1;

/// Prefix of every digest string.
pub const DIGEST_PREFIX: &str = "sha256:";

/// `sha256:<lower-case hex>` of `bytes`.
pub fn sha256_digest(bytes: &[u8]) -> String {
    format!("{DIGEST_PREFIX}{}", hex(&Sha256::digest(bytes)))
}

/// Lower-case hex of `bytes`.
pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut out, b| {
            // Writing to a String cannot fail.
            let _ = write!(out, "{b:02x}");
            out
        })
}

/// The engine that produced a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineInfo {
    /// Always `ferrous-ci-cd`.
    pub name: String,
    /// The crate version.
    pub version: String,
    /// [`PLAN_SEMANTICS`].
    pub plan_semantics: u32,
}

impl EngineInfo {
    /// This engine.
    pub fn current() -> Self {
        Self {
            name: "ferrous-ci-cd".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            plan_semantics: PLAN_SEMANTICS,
        }
    }
}

/// Version control of a workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Vcs {
    /// A Git working tree.
    Git,
    /// No Git working tree.
    None,
}

/// What a run executed against (spec 08, "Source identity").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceIdentity {
    /// Canonical absolute path of the workspace root.
    pub workspace_root: String,
    /// Version control.
    pub vcs: Vcs,
    /// Commit SHA of `HEAD` (`None` without Git or before the first commit).
    pub head: Option<String>,
    /// Current branch (`None` when detached or without Git).
    pub branch: Option<String>,
    /// Whether the working tree differs from `head` (tracked changes or
    /// untracked, non-ignored files); always `false` without Git, where there
    /// is nothing to compare with.
    pub dirty: bool,
    /// Source digest when the run started.
    pub digest: String,
    /// Source digest when the run finished.
    #[serde(default)]
    pub digest_at_finish: Option<String>,
    /// Whether the two digests differ (or the finish digest could not be
    /// computed). A changed source never stops a run, but the run cannot be
    /// commit-ready.
    #[serde(default)]
    pub changed_during_run: bool,
}

/// The definition a run was planned from (spec 08, "Definition and graph
/// identity").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DefinitionIdentity {
    /// The definition file, relative to the workspace root.
    pub path: String,
    /// `sha256:` of the file's bytes.
    pub file_digest: String,
    /// `sha256:` of the canonical JSON IR, the bytes `pipeline emit --format
    /// json` writes (without the trailing newline).
    pub ir_digest: String,
}

impl DefinitionIdentity {
    /// The identity of `config`, read from `path` whose content was
    /// `file_bytes`. Two notations of one pipeline have the same `ir_digest`.
    pub fn new(path: impl Into<String>, file_bytes: &[u8], config: &PipelineConfig) -> Self {
        Self {
            path: path.into(),
            file_digest: sha256_digest(file_bytes),
            ir_digest: ir_digest(config),
        }
    }
}

/// `definition.ir_digest` of `config`: the digest of the same pretty JSON
/// that `pipeline emit --format json` prints (spec 07 guarantees it is
/// byte-stable).
pub fn ir_digest(config: &PipelineConfig) -> String {
    // A `PipelineConfig` always serializes (plain data, string keys).
    let json = serde_json::to_string_pretty(config).unwrap_or_default();
    sha256_digest(json.as_bytes())
}

/// File mode of a source entry, in Git's notation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SourceMode {
    /// A regular file (`100644`).
    File,
    /// An executable file (`100755`).
    Executable,
    /// A symbolic link (`120000`); its content is the target string.
    Symlink,
    /// A Git submodule (`160000`); its content is the recorded commit.
    Submodule,
}

impl SourceMode {
    fn octal(self) -> &'static str {
        match self {
            Self::File => "100644",
            Self::Executable => "100755",
            Self::Symlink => "120000",
            Self::Submodule => "160000",
        }
    }
}

/// Builds the source digest: `sha256:` over the sorted list of
/// `(relative path, file mode, sha256 of content)` (spec 08, "Source
/// identity").
///
/// Each entry contributes `<path>\0<mode>\0<content hex>\n`, sorted by path
/// (byte order), so the digest does not depend on the walk order.
#[derive(Debug, Default)]
pub struct SourceDigestBuilder {
    entries: Vec<(String, SourceMode, String)>,
}

impl SourceDigestBuilder {
    /// An empty builder.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add one entry. `path` is relative to the workspace root with `/`
    /// separators; `content_sha256_hex` is the hex SHA-256 of the content.
    pub fn add(&mut self, path: impl Into<String>, mode: SourceMode, content_sha256_hex: String) {
        self.entries.push((path.into(), mode, content_sha256_hex));
    }

    /// Number of entries added.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no entry was added.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The digest.
    pub fn finish(mut self) -> String {
        self.entries
            .sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
        let mut hasher = Sha256::new();
        for (path, mode, content) in &self.entries {
            hasher.update(path.as_bytes());
            hasher.update([0]);
            hasher.update(mode.octal().as_bytes());
            hasher.update([0]);
            hasher.update(content.as_bytes());
            hasher.update(b"\n");
        }
        format!("{DIGEST_PREFIX}{}", hex(&hasher.finalize()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::value_objects::pipeline_config::{Job, Stage, Trigger};

    #[test]
    fn digests_are_prefixed_lower_case_hex() {
        assert_eq!(
            sha256_digest(b"abc"),
            "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn source_digest_is_independent_of_insertion_order_and_sensitive_to_mode() {
        let mut a = SourceDigestBuilder::new();
        a.add("b.txt", SourceMode::File, "11".into());
        a.add("a.txt", SourceMode::File, "22".into());
        let mut b = SourceDigestBuilder::new();
        b.add("a.txt", SourceMode::File, "22".into());
        b.add("b.txt", SourceMode::File, "11".into());
        assert_eq!(a.finish(), b.finish());

        let mut c = SourceDigestBuilder::new();
        c.add("a.txt", SourceMode::Executable, "22".into());
        c.add("b.txt", SourceMode::File, "11".into());
        let mut d = SourceDigestBuilder::new();
        d.add("a.txt", SourceMode::File, "22".into());
        d.add("b.txt", SourceMode::File, "11".into());
        assert_ne!(c.finish(), d.finish());
    }

    #[test]
    fn ir_digest_ignores_the_file_bytes() {
        let mut job = Job::new("build".into());
        job.add_command("cargo build".into());
        let config = PipelineConfig::new(
            vec![Stage::new("build".into(), vec![job])],
            vec![Trigger::Manual],
        );
        let yaml = DefinitionIdentity::new("p.yaml", b"yaml bytes", &config);
        let json = DefinitionIdentity::new("p.json", b"{ json }", &config);
        assert_eq!(yaml.ir_digest, json.ir_digest);
        assert_ne!(yaml.file_digest, json.file_digest);
    }
}
