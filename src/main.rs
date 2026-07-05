use std::path::PathBuf;

use anyhow::Context;
use clap::Parser as ClapParser;
use scip_perl::{build_index, discover_perl_files, IndexOptions};

/// Generate a SCIP index from Perl source code.
#[derive(ClapParser)]
#[command(name = "scip-perl", version, about)]
struct Cli {
    /// Files or directories to index. Directories are searched recursively for
    /// .pl, .pm, .t, .xs, .pod and .PL files, and any file named `cpanfile`.
    #[arg(default_value = ".")]
    paths: Vec<PathBuf>,

    /// Project root used to compute relative paths. Defaults to the current
    /// working directory.
    #[arg(long)]
    project_root: Option<PathBuf>,

    /// Output path for the SCIP index.
    #[arg(short, long, default_value = "index.scip")]
    output: PathBuf,

    /// CPAN distribution name recorded in generated symbols. Defaults to the
    /// name from META.json/META.yml at the project root, else "perl-project".
    #[arg(long)]
    package_name: Option<String>,

    /// Distribution version recorded in generated symbols. Defaults to the
    /// version from META.json/META.yml at the project root, else "0.0.0".
    #[arg(long)]
    package_version: Option<String>,
}

const DEFAULT_PACKAGE_NAME: &str = "perl-project";
const DEFAULT_PACKAGE_VERSION: &str = "0.0.0";

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    let project_root = match cli.project_root {
        Some(root) => root,
        None => std::env::current_dir().context("failed to determine current directory")?,
    }
    .canonicalize()
    .context("failed to canonicalize project root")?;

    let mut files = Vec::new();
    for path in &cli.paths {
        files.extend(discover_perl_files(path));
    }
    files.sort();
    files.dedup();

    if files.is_empty() {
        anyhow::bail!("no Perl files found in the given paths");
    }

    let meta =
        scip_perl::meta::load(&project_root).context("failed to read distribution metadata")?;
    let (meta_name, meta_version) = match meta {
        Some(m) => (Some(m.name), Some(m.version)),
        None => (None, None),
    };

    let package_name = cli
        .package_name
        .or(meta_name)
        .unwrap_or_else(|| DEFAULT_PACKAGE_NAME.to_string());
    let package_version = cli
        .package_version
        .or(meta_version)
        .unwrap_or_else(|| DEFAULT_PACKAGE_VERSION.to_string());

    let options = IndexOptions {
        project_root,
        package_name,
        package_version,
    };

    let mut had_errors = false;
    let index = build_index(&files, &options, |file, err| {
        had_errors = true;
        eprintln!("warning: {}: {err:#}", file.display());
    })?;

    let document_count = index.documents.len();
    scip::write_message_to_file(&cli.output, index)
        .map_err(|e| anyhow::anyhow!("failed to write {}: {e}", cli.output.display()))?;

    println!(
        "indexed {document_count} file(s) into {}",
        cli.output.display()
    );

    if had_errors {
        std::process::exit(1);
    }
    Ok(())
}
