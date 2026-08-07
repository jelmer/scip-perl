//! Lightweight parser and SCIP indexer for Perl XS files.
//!
//! XS files mix C code with a small set of directives that describe the Perl
//! bindings: `MODULE = X PACKAGE = Y PREFIX = z` lines switch the current Perl
//! package, and XSUB declarations (a return type on one line followed by
//! `func_name(args)` on the next) expose C functions to Perl. The Perl name of
//! an XSUB is its C function name with the current `PREFIX` stripped, if any.
//!
//! We do not attempt to parse the C portion; only MODULE/PACKAGE/PREFIX
//! directives and XSUB names are extracted, which is sufficient to emit
//! subroutine definitions for cross-language navigation.
//!
//! References:
//! - perlxs(1): <https://perldoc.perl.org/perlxs>

use perl_position_tracking::PositionMapper;
use protobuf::{EnumOrUnknown, MessageField, SpecialFields};
use scip::types::{
    symbol_information, Document, Occurrence, PositionEncoding, SymbolInformation, SymbolRole,
    SyntaxKind,
};

use crate::indexer::Exports;
use crate::symbol::SymbolBuilder;

/// A `MODULE = ... PACKAGE = ... PREFIX = ...` directive.
#[derive(Debug, PartialEq, Eq)]
pub struct ModuleDirective {
    /// Byte offset of the start of the line (used for range computation).
    pub line_start: usize,
    /// Byte offset just past the end of the line.
    pub line_end: usize,
    pub module: String,
    /// Package for XSUBs that follow. Defaults to `module` when absent.
    pub package: String,
    /// PREFIX stripped from XSUB names when computing their Perl name.
    pub prefix: Option<String>,
    /// Span of the `module` value within the source, for the reference
    /// occurrence emitted for it.
    pub module_span: (usize, usize),
    /// Span of the `package` value within the source, if PACKAGE was given
    /// explicitly (definition occurrence anchors here).
    pub package_span: Option<(usize, usize)>,
}

/// An XSUB declaration.
#[derive(Debug, PartialEq, Eq)]
pub struct Xsub {
    /// C function name as written in the source.
    pub c_name: String,
    /// Byte span of the C name.
    pub name_span: (usize, usize),
    /// Byte span of the whole declaration (return-type line through the name
    /// line), used as `enclosing_range`.
    pub full_span: (usize, usize),
    /// Index of the [`ModuleDirective`] this XSUB is scoped to.
    pub module_index: usize,
}

/// Parse the XS-specific directives out of `source`.
///
/// C code and non-XS content is ignored. The parse is line-oriented and
/// deliberately forgiving: unrecognised lines are skipped.
pub fn parse(source: &str) -> (Vec<ModuleDirective>, Vec<Xsub>) {
    let mut modules = Vec::new();
    let mut xsubs = Vec::new();

    let lines: Vec<(usize, &str)> = line_offsets(source);
    let mut i = 0;
    while i < lines.len() {
        let (offset, line) = lines[i];
        if let Some(directive) = parse_module_line(offset, line) {
            modules.push(directive);
            i += 1;
            continue;
        }

        if modules.is_empty() {
            // Everything before the first MODULE line is plain C.
            i += 1;
            continue;
        }

        if let Some((next_i, xsub)) = parse_xsub(&lines, i, modules.len() - 1) {
            xsubs.push(xsub);
            i = next_i;
            continue;
        }

        i += 1;
    }

    (modules, xsubs)
}

fn line_offsets(source: &str) -> Vec<(usize, &str)> {
    let mut out = Vec::new();
    let mut pos = 0;
    for line in source.split_inclusive('\n') {
        let trimmed_end = line.trim_end_matches('\n').trim_end_matches('\r');
        out.push((pos, trimmed_end));
        pos += line.len();
    }
    out
}

/// Parse a `MODULE = X [PACKAGE = Y] [PREFIX = z]` line. Returns `None` for
/// any line that is not a MODULE directive.
fn parse_module_line(line_start: usize, line: &str) -> Option<ModuleDirective> {
    if !line.trim_start().starts_with("MODULE") {
        return None;
    }

    let module = take_keyword_value(line, line_start, "MODULE")?;
    let package = take_keyword_value(line, line_start, "PACKAGE");
    let prefix = take_keyword_value(line, line_start, "PREFIX");

    let (package_value, package_span) = match package {
        Some((v, span)) => (v, Some(span)),
        None => (module.0.clone(), None),
    };

    Some(ModuleDirective {
        line_start,
        line_end: line_start + line.len(),
        module: module.0,
        package: package_value,
        prefix: prefix.map(|(v, _)| v),
        module_span: module.1,
        package_span,
    })
}

/// Locate `KEYWORD = value` within `line` and return the value and its absolute
/// span within the source. The keyword must be at line start (allowing leading
/// whitespace) or preceded by whitespace, so `PACKAGE_FOO` does not match `PACKAGE`.
fn take_keyword_value(
    line: &str,
    line_start: usize,
    keyword: &str,
) -> Option<(String, (usize, usize))> {
    let mut search_from = 0;
    let after_kw = loop {
        let rel = line[search_from..].find(keyword)?;
        let pos = search_from + rel;
        let preceded_ok = pos == 0
            || line[..pos]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_whitespace());
        let after = pos + keyword.len();
        let followed_ok = line[after..]
            .chars()
            .next()
            .is_some_and(|c| c.is_whitespace() || c == '=');
        if preceded_ok && followed_ok {
            break after;
        }
        search_from = pos + 1;
    };
    let rest = &line[after_kw..];
    let after_ws = rest.trim_start();
    let stripped = after_ws.strip_prefix('=')?;
    let value_start_in_rest = stripped.len() - stripped.trim_start().len();
    let value_slice = stripped.trim_start();
    let end = value_slice
        .find(|c: char| c.is_whitespace())
        .unwrap_or(value_slice.len());
    if end == 0 {
        return None;
    }
    let value = &value_slice[..end];
    let value_offset_in_line = after_kw + (rest.len() - after_ws.len()) + 1 + value_start_in_rest;
    let start = line_start + value_offset_in_line;
    Some((value.to_string(), (start, start + end)))
}

/// Try to parse an XSUB declaration starting at `lines[i]`.
///
/// An XSUB is a return type on one line followed by `name(args)` on the next
/// line. Blank/comment lines between them are skipped. Directive lines (all
/// caps followed by `:` at the start of a line, e.g. `BOOT:`, `PROTOTYPES:`)
/// are not XSUBs. Preprocessor lines (`#...`) are skipped.
fn parse_xsub(lines: &[(usize, &str)], i: usize, module_index: usize) -> Option<(usize, Xsub)> {
    let (rt_offset, rt_line) = lines[i];
    let rt_trimmed = rt_line.trim();
    if rt_trimmed.is_empty() {
        return None;
    }
    if !is_plausible_return_type(rt_trimmed) {
        return None;
    }

    // Find the next non-skippable line; that is the name line.
    let mut j = i + 1;
    while j < lines.len() {
        let (_, next) = lines[j];
        let t = next.trim();
        if t.is_empty() || t.starts_with('#') {
            j += 1;
            continue;
        }
        break;
    }
    if j >= lines.len() {
        return None;
    }

    let (name_offset, name_line) = lines[j];
    let (name, name_span) = parse_xsub_name(name_offset, name_line)?;

    let full_start = rt_offset;
    let full_end = name_offset + name_line.len();
    Some((
        j + 1,
        Xsub {
            c_name: name,
            name_span,
            full_span: (full_start, full_end),
            module_index,
        },
    ))
}

/// Return type lines are typically a C type: identifiers, `*`, `::` (for
/// class-typed return, e.g. `ClearSilver::HDF`), possibly separated by spaces.
/// They never contain `(`, `)`, `;`, `{`, `}`, or `=`.
fn is_plausible_return_type(line: &str) -> bool {
    if line.starts_with('#') {
        return false;
    }
    // Disqualify XS control directives like `BOOT:`, `PROTOTYPES: DISABLE`,
    // `INCLUDE: ...`, `REQUIRE:`, `VERSIONCHECK:`, `INCLUDE_COMMAND:`, etc.,
    // and section keywords appearing inside XSUB bodies (`CODE:`, `OUTPUT:`,
    // `PPCODE:`, `INIT:`, `PREINIT:`, `CLEANUP:`, `INPUT:`, `ALIAS:`,
    // `OVERLOAD:`, `INTERFACE:`, `INTERFACE_MACRO:`, `C_ARGS:`, `POSTCALL:`,
    // `SCOPE:`, `PROTOTYPE:`, `ATTRS:`, `EXPORT_XSUB_SYMBOLS:`, `FALLBACK:`).
    let bare = line.split(':').next().unwrap_or("");
    if bare.chars().all(|c| c.is_ascii_uppercase() || c == '_')
        && !bare.is_empty()
        && line.contains(':')
    {
        return false;
    }
    // Disqualify anything containing tokens that a return type cannot have.
    if line
        .chars()
        .any(|c| matches!(c, '(' | ')' | ';' | '{' | '}' | '='))
    {
        return false;
    }
    // Must contain at least one identifier char.
    line.chars().any(|c| c.is_ascii_alphabetic() || c == '_')
}

/// Parse the XSUB name from a line like `foo_bar(a, b)`.
fn parse_xsub_name(line_start: usize, line: &str) -> Option<(String, (usize, usize))> {
    let trimmed = line.trim_start();
    let leading = line.len() - trimmed.len();
    let paren = trimmed.find('(')?;
    let name = trimmed[..paren].trim_end();
    if name.is_empty() {
        return None;
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':')
    {
        return None;
    }
    // Reject a leading digit; XSUB names, like C identifiers, do not start
    // with a digit.
    if name.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    let start = line_start + leading;
    Some((name.to_string(), (start, start + name.len())))
}

/// Record each XSUB under its enclosing PACKAGE, so imported calls resolve to
/// the defining XS module the same way they resolve to a `.pm` module.
pub fn collect_exports(source: &str, exports: &mut Exports) {
    let (modules, xsubs) = parse(source);
    for xsub in &xsubs {
        let module = &modules[xsub.module_index];
        let name = perl_name(&xsub.c_name, module.prefix.as_deref()).to_string();
        exports
            .entry(module.package.clone())
            .or_default()
            .insert(name);
    }
}

/// Strip the PREFIX from a C function name to get the Perl-facing name.
pub fn perl_name<'a>(c_name: &'a str, prefix: Option<&str>) -> &'a str {
    match prefix {
        Some(p) if !p.is_empty() => c_name.strip_prefix(p).unwrap_or(c_name),
        _ => c_name,
    }
}

/// Index an XS `source` file into a SCIP [`Document`].
pub fn index(source: &str, relative_path: &str, symbols: &SymbolBuilder) -> Document {
    let (modules, xsubs) = parse(source);
    let mapper = PositionMapper::new(source);

    let mut occurrences = Vec::new();
    let mut symbol_info: std::collections::BTreeMap<String, SymbolInformation> =
        std::collections::BTreeMap::new();

    let define = |occurrences: &mut Vec<Occurrence>,
                  symbol_info: &mut std::collections::BTreeMap<String, SymbolInformation>,
                  symbol: &str,
                  display_name: &str,
                  kind: symbol_information::Kind,
                  name_range: Vec<i32>,
                  enclosing_range: Vec<i32>,
                  roles: i32,
                  syntax_kind: SyntaxKind,
                  enclosing_symbol: &str| {
        symbol_info
            .entry(symbol.to_string())
            .or_insert_with(|| SymbolInformation {
                symbol: symbol.to_string(),
                documentation: Vec::new(),
                relationships: Vec::new(),
                kind: EnumOrUnknown::new(kind),
                display_name: display_name.to_string(),
                signature_documentation: MessageField::none(),
                enclosing_symbol: enclosing_symbol.to_string(),
                special_fields: SpecialFields::new(),
            });
        occurrences.push(Occurrence {
            range: name_range,
            symbol: symbol.to_string(),
            symbol_roles: roles,
            override_documentation: Vec::new(),
            syntax_kind: EnumOrUnknown::new(syntax_kind),
            diagnostics: Vec::new(),
            enclosing_range,
            special_fields: SpecialFields::new(),
        });
    };

    let byte_range = |a: usize, b: usize| -> Vec<i32> {
        let start = mapper.byte_to_lsp_pos(a);
        let end = mapper.byte_to_lsp_pos(b);
        vec![
            start.line as i32,
            start.character as i32,
            end.line as i32,
            end.character as i32,
        ]
    };

    for module in &modules {
        // Emit an import-style reference to the MODULE (top-level distribution
        // namespace): it mirrors what a `use Module` line would do in .pm.
        let module_symbol = symbols.package(&module.module);
        occurrences.push(Occurrence {
            range: byte_range(module.module_span.0, module.module_span.1),
            symbol: module_symbol,
            symbol_roles: SymbolRole::Import as i32,
            override_documentation: Vec::new(),
            syntax_kind: EnumOrUnknown::new(SyntaxKind::IdentifierNamespace),
            diagnostics: Vec::new(),
            enclosing_range: byte_range(module.line_start, module.line_end),
            special_fields: SpecialFields::new(),
        });

        // Emit a definition for the PACKAGE (or the module, when PACKAGE is
        // absent), so `Foo::Bar::` navigates here.
        let package_symbol = symbols.package(&module.package);
        let (name_span, kind_for_pkg_ref) = match module.package_span {
            Some(span) => (span, false),
            None => (module.module_span, true),
        };
        // Avoid double-adding when we already emitted an import above at the
        // exact same span for the same symbol.
        if kind_for_pkg_ref && package_symbol == symbols.package(&module.module) {
            // The import occurrence above already covers this span; still
            // record the SymbolInformation entry so navigation panels see it.
            symbol_info
                .entry(package_symbol.clone())
                .or_insert_with(|| SymbolInformation {
                    symbol: package_symbol.clone(),
                    documentation: Vec::new(),
                    relationships: Vec::new(),
                    kind: EnumOrUnknown::new(symbol_information::Kind::Namespace),
                    display_name: module.package.clone(),
                    signature_documentation: MessageField::none(),
                    enclosing_symbol: String::new(),
                    special_fields: SpecialFields::new(),
                });
        } else {
            define(
                &mut occurrences,
                &mut symbol_info,
                &package_symbol,
                &module.package,
                symbol_information::Kind::Namespace,
                byte_range(name_span.0, name_span.1),
                byte_range(module.line_start, module.line_end),
                SymbolRole::Definition as i32,
                SyntaxKind::IdentifierNamespace,
                "",
            );
        }
    }

    for xsub in &xsubs {
        let module = &modules[xsub.module_index];
        let perl = perl_name(&xsub.c_name, module.prefix.as_deref());
        let symbol = symbols.subroutine(&module.package, perl);
        let package_symbol = symbols.package(&module.package);
        define(
            &mut occurrences,
            &mut symbol_info,
            &symbol,
            perl,
            symbol_information::Kind::Method,
            byte_range(xsub.name_span.0, xsub.name_span.1),
            byte_range(xsub.full_span.0, xsub.full_span.1),
            SymbolRole::Definition as i32,
            SyntaxKind::IdentifierFunctionDefinition,
            &package_symbol,
        );
    }

    let mut document = Document::new();
    document.language = "xs".to_string();
    document.relative_path = relative_path.to_string();
    document.occurrences = occurrences;
    document.symbols = symbol_info.into_values().collect();
    document.position_encoding =
        EnumOrUnknown::new(PositionEncoding::UTF16CodeUnitOffsetFromLineStart);
    document
}

#[cfg(test)]
mod tests {
    use super::*;

    fn builder() -> SymbolBuilder {
        SymbolBuilder::new("test-dist", "0.1.0")
    }

    #[test]
    fn parses_module_line_with_all_fields() {
        let src = "MODULE = Foo::Bar PACKAGE = Foo::Bar::Baz PREFIX = fb_\n";
        let (modules, xsubs) = parse(src);
        assert!(xsubs.is_empty());
        assert_eq!(modules.len(), 1);
        assert_eq!(modules[0].module, "Foo::Bar");
        assert_eq!(modules[0].package, "Foo::Bar::Baz");
        assert_eq!(modules[0].prefix.as_deref(), Some("fb_"));
    }

    #[test]
    fn parses_module_line_with_defaults() {
        let src = "MODULE = Foo\n";
        let (modules, _) = parse(src);
        assert_eq!(modules[0].module, "Foo");
        assert_eq!(modules[0].package, "Foo");
        assert!(modules[0].prefix.is_none());
    }

    #[test]
    fn parses_module_line_with_tabs() {
        let src = "MODULE = ClearSilver\t\tPACKAGE = ClearSilver::HDF\tPREFIX = perlhdf_\n";
        let (modules, _) = parse(src);
        assert_eq!(modules[0].module, "ClearSilver");
        assert_eq!(modules[0].package, "ClearSilver::HDF");
        assert_eq!(modules[0].prefix.as_deref(), Some("perlhdf_"));
    }

    #[test]
    fn skips_control_directives() {
        let src = "MODULE = Foo PACKAGE = Foo\n\
                   PROTOTYPES: DISABLE\n\
                   BOOT:\n\
                     some_c_code();\n";
        let (_, xsubs) = parse(src);
        assert!(xsubs.is_empty());
    }

    #[test]
    fn parses_xsub_declaration() {
        let src = "MODULE = Foo PACKAGE = Foo PREFIX = foo_\n\
                   \n\
                   int\n\
                   foo_add(a, b)\n\
                     int a\n\
                     int b\n";
        let (_, xsubs) = parse(src);
        assert_eq!(xsubs.len(), 1);
        assert_eq!(xsubs[0].c_name, "foo_add");
    }

    #[test]
    fn skips_c_code_before_first_module() {
        let src = "#include \"EXTERN.h\"\n\
                   static int helper(void) { return 0; }\n\
                   \n\
                   MODULE = Foo PACKAGE = Foo\n\
                   \n\
                   int\n\
                   real_xsub()\n";
        let (modules, xsubs) = parse(src);
        assert_eq!(modules.len(), 1);
        assert_eq!(xsubs.len(), 1);
        assert_eq!(xsubs[0].c_name, "real_xsub");
    }

    #[test]
    fn perl_name_strips_prefix() {
        assert_eq!(perl_name("foo_add", Some("foo_")), "add");
        assert_eq!(perl_name("bar", Some("foo_")), "bar");
        assert_eq!(perl_name("foo_add", None), "foo_add");
    }

    #[test]
    fn indexes_xsub_as_scoped_subroutine() {
        let src = "MODULE = Foo::Bar PACKAGE = Foo::Bar PREFIX = fb_\n\
                   \n\
                   int\n\
                   fb_add(a, b)\n";
        let doc = index(src, "Foo.xs", &builder());
        let sub = doc
            .symbols
            .iter()
            .find(|s| s.display_name == "add")
            .expect("add symbol");
        assert_eq!(sub.symbol, "scip-perl cpan test-dist 0.1.0 Foo/Bar/add().");
        assert_eq!(
            sub.kind.enum_value().unwrap(),
            symbol_information::Kind::Method
        );
        assert_eq!(
            sub.enclosing_symbol,
            "scip-perl cpan test-dist 0.1.0 Foo/Bar/"
        );
    }

    #[test]
    fn indexes_module_as_namespace_import() {
        let src = "MODULE = Foo::Bar PACKAGE = Foo::Bar::Baz\n";
        let doc = index(src, "Foo.xs", &builder());
        let import = doc
            .occurrences
            .iter()
            .find(|o| o.symbol_roles == SymbolRole::Import as i32)
            .expect("import occurrence");
        assert_eq!(import.symbol, "scip-perl cpan test-dist 0.1.0 Foo/Bar/");
        assert_eq!(import.enclosing_range, vec![0, 0, 0, 41]);
        let def = doc
            .occurrences
            .iter()
            .find(|o| {
                o.symbol_roles == SymbolRole::Definition as i32
                    && o.symbol == "scip-perl cpan test-dist 0.1.0 Foo/Bar/Baz/"
            })
            .expect("package definition");
        // Line 0, defined at the PACKAGE = span.
        assert_eq!(def.range.first(), Some(&0));
    }

    #[test]
    fn multiple_module_blocks_switch_package() {
        let src = "MODULE = M PACKAGE = A PREFIX = a_\n\
                   \n\
                   int\n\
                   a_one()\n\
                   \n\
                   MODULE = M PACKAGE = B PREFIX = b_\n\
                   \n\
                   int\n\
                   b_two()\n";
        let doc = index(src, "M.xs", &builder());
        assert!(doc
            .symbols
            .iter()
            .any(|s| s.symbol == "scip-perl cpan test-dist 0.1.0 A/one()."));
        assert!(doc
            .symbols
            .iter()
            .any(|s| s.symbol == "scip-perl cpan test-dist 0.1.0 B/two()."));
    }

    #[test]
    fn collect_exports_records_xsubs_with_prefix_stripped() {
        let src = "MODULE = Foo PACKAGE = Foo::Bar PREFIX = fb_\n\
                   \n\
                   int\n\
                   fb_add(a, b)\n\
                   \n\
                   int\n\
                   fb_mul(a, b)\n";
        let mut exports = Exports::new();
        collect_exports(src, &mut exports);
        let bar: std::collections::BTreeSet<_> = exports
            .get("Foo::Bar")
            .unwrap()
            .iter()
            .map(String::as_str)
            .collect();
        assert_eq!(bar, ["add", "mul"].into_iter().collect());
    }
}
