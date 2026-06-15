//! Reading CPAN distribution metadata (`META.json` / `META.yml`).
//!
//! The CPAN Meta Spec records a distribution's `name` and `version` at the top
//! level of `META.json` (v2) and `META.yml` (v1.4). When present, these provide
//! better defaults for the SCIP package descriptor than the placeholder values,
//! so generated symbols are self-describing without the user passing flags.

use std::path::Path;

use anyhow::Context;
use serde::Deserialize;

/// The subset of CPAN distribution metadata we care about.
#[derive(Debug, Deserialize, PartialEq, Eq)]
pub struct DistributionMeta {
    pub name: String,
    /// `version` is a string in META.json but a bare number is valid YAML, so
    /// accept both shapes.
    #[serde(deserialize_with = "version_string")]
    pub version: String,
}

/// Metadata files to consult, in order of preference. `MYMETA.*` is generated
/// at configure time and reflects the actual build, so it wins over the static
/// `META.*`; JSON (spec v2) is preferred over the older YAML form.
const META_FILES: &[&str] = &["MYMETA.json", "META.json", "MYMETA.yml", "META.yml"];

/// Load distribution metadata from the first recognised file found in `dir`.
///
/// Returns `Ok(None)` when no metadata file exists. A file that exists but
/// cannot be parsed is an error rather than silently ignored.
pub fn load(dir: &Path) -> anyhow::Result<Option<DistributionMeta>> {
    for name in META_FILES {
        let path = dir.join(name);
        if !path.is_file() {
            continue;
        }
        let contents = std::fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let meta: DistributionMeta = if name.ends_with(".json") {
            serde_json::from_str(&contents)
                .with_context(|| format!("failed to parse {}", path.display()))?
        } else {
            serde_norway::from_str(&contents)
                .with_context(|| format!("failed to parse {}", path.display()))?
        };
        return Ok(Some(meta));
    }
    Ok(None)
}

fn version_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Version {
        Str(String),
        Num(f64),
    }

    Ok(match Version::deserialize(deserializer)? {
        Version::Str(s) => s,
        // A whole number like `1` would otherwise stringify as "1" anyway, but
        // f64 renders e.g. `1.0` -> "1", so trim the trailing ".0".
        Version::Num(n) if n.fract() == 0.0 => (n as i64).to_string(),
        Version::Num(n) => n.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(name: &str, version: &str) -> DistributionMeta {
        DistributionMeta {
            name: name.to_string(),
            version: version.to_string(),
        }
    }

    #[test]
    fn returns_none_when_no_metadata_file() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load(dir.path()).unwrap(), None);
    }

    #[test]
    fn reads_meta_json() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("META.json"),
            r#"{"name":"My-Dist","version":"1.23"}"#,
        )
        .unwrap();
        assert_eq!(load(dir.path()).unwrap(), Some(meta("My-Dist", "1.23")));
    }

    #[test]
    fn reads_meta_yml() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("META.yml"),
            "name: My-Dist\nversion: 1.23\n",
        )
        .unwrap();
        assert_eq!(load(dir.path()).unwrap(), Some(meta("My-Dist", "1.23")));
    }

    #[test]
    fn yaml_numeric_version_becomes_string() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("META.yml"), "name: My-Dist\nversion: 5\n").unwrap();
        assert_eq!(load(dir.path()).unwrap(), Some(meta("My-Dist", "5")));
    }

    #[test]
    fn mymeta_json_wins_over_meta_json() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("META.json"),
            r#"{"name":"Static","version":"1.0"}"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("MYMETA.json"),
            r#"{"name":"Built","version":"2.0"}"#,
        )
        .unwrap();
        assert_eq!(load(dir.path()).unwrap(), Some(meta("Built", "2.0")));
    }

    #[test]
    fn json_wins_over_yaml() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("META.json"),
            r#"{"name":"Json","version":"1.0"}"#,
        )
        .unwrap();
        std::fs::write(dir.path().join("META.yml"), "name: Yaml\nversion: 2.0\n").unwrap();
        assert_eq!(load(dir.path()).unwrap(), Some(meta("Json", "1.0")));
    }

    #[test]
    fn malformed_metadata_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("META.json"), "{not valid json").unwrap();
        assert!(load(dir.path()).is_err());
    }
}
