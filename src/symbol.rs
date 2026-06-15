//! Construction of SCIP symbol strings for Perl entities.
//!
//! SCIP symbols are structured identifiers of the form
//! `<scheme> <package-manager> <package-name> <version> <descriptors>`. We use
//! a fixed scheme of `scip-perl` and the `cpan` package manager. Descriptors
//! encode the path to an entity: a package becomes a namespace descriptor, a
//! subroutine a method descriptor, and a package-scoped variable a term
//! descriptor.

use protobuf::{EnumOrUnknown, MessageField, SpecialFields};
use scip::symbol::format_symbol;
use scip::types::{descriptor::Suffix, Descriptor, Package, Symbol};

pub const SCHEME: &str = "scip-perl";
pub const PACKAGE_MANAGER: &str = "cpan";

/// Builder for SCIP symbol strings scoped to a single distribution/package.
pub struct SymbolBuilder {
    package_name: String,
    package_version: String,
}

impl SymbolBuilder {
    pub fn new(package_name: impl Into<String>, package_version: impl Into<String>) -> Self {
        Self {
            package_name: package_name.into(),
            package_version: package_version.into(),
        }
    }

    fn descriptor(name: &str, suffix: Suffix) -> Descriptor {
        Descriptor {
            name: name.to_string(),
            disambiguator: String::new(),
            suffix: EnumOrUnknown::new(suffix),
            special_fields: SpecialFields::new(),
        }
    }

    fn format(&self, descriptors: Vec<Descriptor>) -> String {
        let symbol = Symbol {
            scheme: SCHEME.to_string(),
            package: MessageField::some(Package {
                manager: PACKAGE_MANAGER.to_string(),
                name: self.package_name.clone(),
                version: self.package_version.clone(),
                special_fields: SpecialFields::new(),
            }),
            descriptors,
            special_fields: SpecialFields::new(),
        };
        format_symbol(symbol)
    }

    /// Symbol for a Perl package/namespace, e.g. `Foo::Bar`. Each `::`-separated
    /// component becomes its own namespace descriptor.
    pub fn package(&self, perl_package: &str) -> String {
        self.format(self.namespace_descriptors(perl_package))
    }

    /// Symbol for a subroutine `sub_name` defined in `perl_package`.
    pub fn subroutine(&self, perl_package: &str, sub_name: &str) -> String {
        let mut descriptors = self.namespace_descriptors(perl_package);
        descriptors.push(Self::descriptor(sub_name, Suffix::Method));
        self.format(descriptors)
    }

    /// Symbol for a package-scoped variable (e.g. `our`/`local`), encoded as a
    /// term descriptor including its sigil.
    pub fn package_variable(&self, perl_package: &str, sigil: &str, name: &str) -> String {
        let mut descriptors = self.namespace_descriptors(perl_package);
        descriptors.push(Self::descriptor(&format!("{sigil}{name}"), Suffix::Term));
        self.format(descriptors)
    }

    fn namespace_descriptors(&self, perl_package: &str) -> Vec<Descriptor> {
        perl_package
            .split("::")
            .filter(|c| !c.is_empty())
            .map(|c| Self::descriptor(c, Suffix::Namespace))
            .collect()
    }
}

/// Symbol for a lexical (`my`/`state`) variable, scoped to one document. SCIP
/// local symbols use the dedicated `local <id>` form rather than a structured
/// descriptor path, so they never collide across files.
pub fn local_symbol(id: usize) -> String {
    format!("local {id}")
}
