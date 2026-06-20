//! SCIP index generation for Perl source code.
//!
//! Parses Perl with [`perl_parser`] and emits a [SCIP] index describing
//! definitions and references for packages, subroutines and variables.
//!
//! [SCIP]: https://github.com/sourcegraph/scip

pub mod indexer;
pub mod meta;
pub mod pod;
pub mod symbol;
pub mod xs;

use std::path::{Path, PathBuf};

use protobuf::{EnumOrUnknown, MessageField, SpecialFields};
use scip::types::{Index, Metadata, ProtocolVersion, TextEncoding, ToolInfo};
use walkdir::WalkDir;

use crate::indexer::{DocumentIndexer, Exports};
use crate::symbol::SymbolBuilder;

/// Options controlling index generation.
pub struct IndexOptions {
    /// Absolute path to the project root; relative paths are computed from it.
    pub project_root: PathBuf,
    /// CPAN distribution name recorded in symbols.
    pub package_name: String,
    /// Distribution version recorded in symbols.
    pub package_version: String,
}

const TOOL_NAME: &str = "scip-perl";
const TOOL_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Build a SCIP [`Index`] for the given Perl source files.
///
/// Files that fail to parse are reported to `on_error` and skipped, so a single
/// malformed file does not abort the whole run.
pub fn build_index<F>(
    files: &[PathBuf],
    options: &IndexOptions,
    mut on_error: F,
) -> anyhow::Result<Index>
where
    F: FnMut(&Path, &anyhow::Error),
{
    // First pass: collect the subroutines each package defines, so imported
    // calls can be resolved to their defining module.
    let mut sources = Vec::with_capacity(files.len());
    let mut exports = Exports::new();
    for file in files {
        let source = std::fs::read_to_string(file)
            .map_err(|e| anyhow::anyhow!("failed to read {}: {e}", file.display()))?;
        if is_xs_path(file) {
            crate::xs::collect_exports(&source, &mut exports);
        } else {
            crate::indexer::collect_exports(&source, &mut exports);
        }
        sources.push((file, source));
    }

    let mut documents = Vec::new();
    for (file, source) in &sources {
        let relative_path = relative_path(&options.project_root, file);
        let builder = SymbolBuilder::new(
            options.package_name.clone(),
            options.package_version.clone(),
        );

        if is_xs_path(file) {
            documents.push(crate::xs::index(source, &relative_path, &builder));
            continue;
        }

        match DocumentIndexer::index(source, &relative_path, builder, &exports) {
            Ok(document) => documents.push(document),
            Err(e) => on_error(file, &e),
        }
    }

    let metadata = Metadata {
        version: EnumOrUnknown::new(ProtocolVersion::UnspecifiedProtocolVersion),
        tool_info: MessageField::some(ToolInfo {
            name: TOOL_NAME.to_string(),
            version: TOOL_VERSION.to_string(),
            arguments: Vec::new(),
            special_fields: SpecialFields::new(),
        }),
        project_root: format!("file://{}", options.project_root.display()),
        text_document_encoding: EnumOrUnknown::new(TextEncoding::UTF8),
        special_fields: SpecialFields::new(),
    };

    Ok(Index {
        metadata: MessageField::some(metadata),
        documents,
        external_symbols: Vec::new(),
        special_fields: SpecialFields::new(),
    })
}

/// Recursively collect Perl source files under `root`.
///
/// Recognises the extensions `.pl`, `.pm`, `.t`, `.xs`, `.pod` and `.PL`
/// (case-insensitively), plus the bare filename `cpanfile`.
pub fn discover_perl_files(root: &Path) -> Vec<PathBuf> {
    if root.is_file() {
        return vec![root.to_path_buf()];
    }
    WalkDir::new(root)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| entry.into_path())
        .filter(|path| is_perl_file(path))
        .collect()
}

/// Whether `path` names a file this indexer should process.
fn is_perl_file(path: &Path) -> bool {
    if path.file_name().and_then(|n| n.to_str()) == Some("cpanfile") {
        return true;
    }
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .as_deref(),
        Some("pl" | "pm" | "t" | "xs" | "pod")
    )
}

fn is_xs_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("xs"))
        .unwrap_or(false)
}

/// The path of `file` relative to the project `root`, as a clean root-relative
/// SCIP `relative_path` (no leading `./`). `root` is absolute (canonicalized by
/// the caller); `file` may be relative (e.g. `./inc/Foo.pm` when the tool was run
/// with a relative path argument), so it is resolved to absolute before stripping
/// the root. Falls back to the input with any leading `./` removed if it can't be
/// made relative to the root.
fn relative_path(root: &Path, file: &Path) -> String {
    let absolute = file
        .canonicalize()
        .unwrap_or_else(|_| std::env::current_dir().unwrap_or_default().join(file));
    let rel = absolute.strip_prefix(root).unwrap_or(file);
    rel.strip_prefix("./")
        .unwrap_or(rel)
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn recognises_standard_extensions() {
        for name in [
            "foo.pl",
            "Foo.pm",
            "t/some.t",
            "src/Foo.xs",
            "docs/Guide.pod",
        ] {
            assert!(is_perl_file(Path::new(name)), "{name}");
        }
    }

    #[test]
    fn recognises_uppercase_extensions() {
        for name in ["Makefile.PL", "Build.PL", "Foo.PM"] {
            assert!(is_perl_file(Path::new(name)), "{name}");
        }
    }

    #[test]
    fn recognises_cpanfile_by_name() {
        assert!(is_perl_file(Path::new("cpanfile")));
        assert!(is_perl_file(Path::new("dist/cpanfile")));
    }

    #[test]
    fn ignores_unrelated_files() {
        for name in ["README.md", "Cargo.toml", "cpanfile.bak", "foo.txt"] {
            assert!(!is_perl_file(Path::new(name)), "{name}");
        }
    }

    #[test]
    fn relative_path_is_root_relative_without_dot_slash() {
        // A real tree so canonicalize() resolves; the canonicalized root is what
        // the tool passes in.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("inc/Module/Install")).unwrap();
        let target = root.join("inc/Module/Install/Base.pm");
        fs::write(&target, "1;\n").unwrap();

        // An absolute file under the root strips cleanly.
        assert_eq!(relative_path(&root, &target), "inc/Module/Install/Base.pm");

        // A `./`-relative path (as WalkDir yields when run with a relative arg)
        // resolves to the same root-relative path -- no leading `./`. Run from the
        // root so the relative path resolves there.
        let prev = std::env::current_dir().unwrap();
        std::env::set_current_dir(&root).unwrap();
        let dotted = std::path::Path::new("./inc/Module/Install/Base.pm");
        let got = relative_path(&root, dotted);
        std::env::set_current_dir(prev).unwrap();
        assert_eq!(got, "inc/Module/Install/Base.pm");
    }
}
