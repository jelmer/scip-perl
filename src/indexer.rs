//! Walks a parsed Perl AST and emits SCIP occurrences and symbol information
//! for a single source document.

use std::collections::{BTreeMap, HashMap, HashSet};

use perl_parser::{Node, NodeKind, Parser, SourceLocation};
use perl_position_tracking::PositionMapper;
use protobuf::{EnumOrUnknown, MessageField, SpecialFields};
use scip::types::{
    symbol_information, Document, Occurrence, PositionEncoding, SymbolInformation, SymbolRole,
    SyntaxKind,
};

use crate::symbol::{local_symbol, SymbolBuilder};

const DEFAULT_PACKAGE: &str = "main";

/// Maps each package to the subroutine names it defines, used to resolve
/// imported function calls to their defining module.
pub type Exports = HashMap<String, HashSet<String>>;

/// Scan `source` for the subroutines each package defines, contributing to a
/// project-wide [`Exports`] map. Parse failures are ignored, so a malformed file
/// simply contributes nothing.
pub fn collect_exports(source: &str, exports: &mut Exports) {
    let Ok(ast) = Parser::new(source).parse() else {
        return;
    };
    collect_node(&ast, &mut DEFAULT_PACKAGE.to_string(), exports);
}

/// Walk `node`, recording defined subroutines under the current `package`. A
/// statement-form `package Foo;` updates `package` for the siblings that follow,
/// matching how the parser keeps them as siblings rather than children.
fn collect_node(node: &Node, package: &mut String, exports: &mut Exports) {
    match &node.kind {
        NodeKind::Package {
            name,
            block: Some(block),
            ..
        } => {
            let mut inner = name.clone();
            collect_node(block, &mut inner, exports);
        }
        NodeKind::Package { name, .. } => *package = name.clone(),
        NodeKind::Subroutine {
            name: Some(name), ..
        }
        | NodeKind::Method { name, .. } => {
            exports
                .entry(package.clone())
                .or_default()
                .insert(name.clone());
        }
        NodeKind::Class { name, body, .. } => {
            let mut inner = name.clone();
            collect_node(body, &mut inner, exports);
        }
        _ => node.for_each_child(|child| collect_node(child, package, exports)),
    }
}

/// Indexes a single Perl document into a SCIP [`Document`].
pub struct DocumentIndexer<'a> {
    source: &'a str,
    mapper: PositionMapper,
    symbols: SymbolBuilder,
    occurrences: Vec<Occurrence>,
    /// Symbol metadata keyed by symbol string, so each symbol is described once.
    symbol_info: BTreeMap<String, SymbolInformation>,
    /// Stack of enclosing package names; the top is the current scope.
    package_stack: Vec<String>,
    /// Lexical variables in scope, mapping `sigil+name` to a local symbol id.
    lexicals: Vec<HashMap<String, String>>,
    next_local: usize,
    /// Stack of enclosing named-definition symbols (subs, classes, packages),
    /// used to populate `enclosing_symbol` for nested definitions.
    enclosing_def: Vec<String>,
    /// Locations from the root to the node currently being visited.
    ast_path: Vec<SourceLocation>,
    /// POD documentation sections parsed from the source, in order of
    /// appearance; matched to definitions by source position.
    pod_docs: Vec<crate::pod::Section>,
    /// Subroutines each package defines across the project, used to resolve
    /// imported calls.
    exports: &'a Exports,
    /// Names imported into this file via `use Module LIST`, mapped to the module
    /// that defines them.
    imports: HashMap<String, String>,
    /// Inferred class of a lexical scalar, keyed by its local symbol id, from
    /// constructor assignments like `my $obj = Foo->new`.
    var_types: HashMap<String, String>,
}

impl<'a> DocumentIndexer<'a> {
    pub fn new(source: &'a str, symbols: SymbolBuilder, exports: &'a Exports) -> Self {
        Self {
            source,
            mapper: PositionMapper::new(source),
            symbols,
            occurrences: Vec::new(),
            symbol_info: BTreeMap::new(),
            package_stack: vec![DEFAULT_PACKAGE.to_string()],
            lexicals: vec![HashMap::new()],
            next_local: 0,
            enclosing_def: Vec::new(),
            ast_path: Vec::new(),
            pod_docs: crate::pod::extract(source),
            exports,
            imports: HashMap::new(),
            var_types: HashMap::new(),
        }
    }

    /// Parse `source` and build a SCIP document for `relative_path`. `exports`
    /// holds the project-wide subroutine map used to resolve imported calls.
    pub fn index(
        source: &'a str,
        relative_path: &str,
        symbols: SymbolBuilder,
        exports: &'a Exports,
    ) -> anyhow::Result<Document> {
        let mut parser = Parser::new(source);
        let ast = parser
            .parse()
            .map_err(|e| anyhow::anyhow!("failed to parse {relative_path}: {e}"))?;

        let mut indexer = Self::new(source, symbols, exports);
        indexer.visit(&ast);

        let mut document = Document::new();
        document.language = "perl".to_string();
        document.relative_path = relative_path.to_string();
        document.occurrences = indexer.occurrences;
        document.symbols = indexer.symbol_info.into_values().collect();
        document.position_encoding =
            EnumOrUnknown::new(PositionEncoding::UTF16CodeUnitOffsetFromLineStart);
        Ok(document)
    }

    fn current_package(&self) -> &str {
        self.package_stack
            .last()
            .map(String::as_str)
            .unwrap_or(DEFAULT_PACKAGE)
    }

    /// Convert a byte span into the SCIP `[start_line, start_char, end_line, end_char]`
    /// range encoding (0-based, UTF-16 code units).
    fn range(&self, loc: SourceLocation) -> Vec<i32> {
        let start = self.mapper.byte_to_lsp_pos(loc.start);
        let end = self.mapper.byte_to_lsp_pos(loc.end);
        vec![
            start.line as i32,
            start.character as i32,
            end.line as i32,
            end.character as i32,
        ]
    }

    /// Find the byte span of `needle` within `loc`, used to narrow an
    /// occurrence onto a name when the AST only gives a coarse span. Falls back
    /// to the whole span when the text cannot be located.
    fn name_span(&self, loc: SourceLocation, needle: &str) -> SourceLocation {
        let slice = &self.source[loc.start.min(self.source.len())..loc.end.min(self.source.len())];
        match slice.find(needle) {
            Some(offset) => SourceLocation {
                start: loc.start + offset,
                end: loc.start + offset + needle.len(),
            },
            None => loc,
        }
    }

    /// Return the node span widened to include its immediate children. Most
    /// parser nodes already do this, but declaration nodes can stop before
    /// their initializer.
    fn node_span(node: &Node) -> SourceLocation {
        // SourceLocation is Copy, so this mutates a local value, not the AST.
        let mut span = node.location;
        node.for_each_child(|child| {
            span.start = span.start.min(child.location.start);
            span.end = span.end.max(child.location.end);
        });
        span
    }

    fn add_occurrence(
        &mut self,
        loc: SourceLocation,
        symbol: String,
        roles: i32,
        syntax_kind: SyntaxKind,
    ) {
        let enclosing_range = self
            .ast_path
            .iter()
            .rfind(|parent| parent.start != loc.start || parent.end != loc.end)
            .copied()
            .map(|parent| self.range(parent))
            .unwrap_or_default();
        self.occurrences.push(Occurrence {
            range: self.range(loc),
            symbol,
            symbol_roles: roles,
            override_documentation: Vec::new(),
            syntax_kind: EnumOrUnknown::new(syntax_kind),
            diagnostics: Vec::new(),
            enclosing_range,
            special_fields: SpecialFields::new(),
        });
    }

    fn define_symbol(&mut self, symbol: &str, display_name: &str, kind: symbol_information::Kind) {
        // The enclosing definition is the parent in the symbol hierarchy, unless
        // it is this symbol itself (a definition records its own symbol on the
        // stack before defining nested members).
        let enclosing = self
            .enclosing_def
            .last()
            .filter(|parent| parent.as_str() != symbol)
            .cloned()
            .unwrap_or_default();
        self.symbol_info
            .entry(symbol.to_string())
            .or_insert_with(|| SymbolInformation {
                symbol: symbol.to_string(),
                documentation: Vec::new(),
                relationships: Vec::new(),
                kind: EnumOrUnknown::new(kind),
                display_name: display_name.to_string(),
                signature_documentation: MessageField::none(),
                enclosing_symbol: enclosing,
                special_fields: SpecialFields::new(),
            });
    }

    /// Emit a definition occurrence whose `enclosing_range` spans the entire
    /// definition node, enabling document outline and code folding.
    fn add_definition(
        &mut self,
        name_loc: SourceLocation,
        full_loc: SourceLocation,
        symbol: String,
        roles: i32,
        syntax_kind: SyntaxKind,
    ) {
        let enclosing_range = self.range(full_loc);
        self.occurrences.push(Occurrence {
            range: self.range(name_loc),
            symbol,
            symbol_roles: roles,
            override_documentation: Vec::new(),
            syntax_kind: EnumOrUnknown::new(syntax_kind),
            diagnostics: Vec::new(),
            enclosing_range,
            special_fields: SpecialFields::new(),
        });
    }

    /// Attach documentation to an already defined `symbol`. A `#` comment block
    /// directly above the definition takes precedence; failing that, POD for
    /// `pod_name` preceding the definition is used. Does nothing if neither is
    /// present.
    fn document_definition(&mut self, symbol: &str, def_start: usize, pod_name: Option<&str>) {
        // Always consume the matching POD section, even when a comment wins, so
        // it cannot later attach to an unrelated same-named definition.
        let pod =
            pod_name.and_then(|name| crate::pod::document(&mut self.pod_docs, name, def_start));
        let docs = self.doc_comment_above(def_start).into_iter().next().or(pod);
        let Some(docs) = docs else {
            return;
        };
        if let Some(info) = self.symbol_info.get_mut(symbol) {
            if info.documentation.is_empty() {
                info.documentation = vec![docs];
            }
        }
    }

    /// Collect a contiguous block of `#` comment lines directly above the line
    /// containing `def_start`. The leading `#` (and one optional space) is
    /// stripped from each line. Returns a single joined doc string, or empty if
    /// there is no comment block.
    fn doc_comment_above(&self, def_start: usize) -> Vec<String> {
        let before = &self.source[..def_start.min(self.source.len())];
        // Walk back over the (possibly partial) definition line to its start.
        let line_start = before.rfind('\n').map(|i| i + 1).unwrap_or(0);
        let mut lines: Vec<&str> = before[..line_start].lines().collect();

        let mut comment_lines = Vec::new();
        while let Some(line) = lines.pop() {
            let trimmed = line.trim_start();
            if trimmed.starts_with('#') {
                let rest = trimmed.trim_start_matches('#');
                comment_lines.push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
            } else if trimmed.is_empty() && comment_lines.is_empty() {
                // Skip blank lines between the comment and the definition.
                continue;
            } else {
                break;
            }
        }

        if comment_lines.is_empty() {
            return Vec::new();
        }
        comment_lines.reverse();
        vec![comment_lines.join("\n")]
    }

    fn lookup_lexical(&self, key: &str) -> Option<String> {
        self.lexicals
            .iter()
            .rev()
            .find_map(|scope| scope.get(key).cloned())
    }

    fn declare_lexical(&mut self, key: String) -> String {
        let symbol = local_symbol(self.next_local);
        self.next_local += 1;
        self.lexicals
            .last_mut()
            .expect("scope stack never empty")
            .insert(key, symbol.clone());
        symbol
    }

    fn visit(&mut self, node: &Node) {
        self.ast_path.push(Self::node_span(node));
        match &node.kind {
            NodeKind::Package {
                name,
                name_span,
                block,
            } => {
                let symbol = self.symbols.package(name);
                self.define_symbol(&symbol, name, symbol_information::Kind::Namespace);
                self.document_definition(&symbol, node.location.start, None);
                self.add_definition(
                    *name_span,
                    node.location,
                    symbol.clone(),
                    SymbolRole::Definition as i32,
                    SyntaxKind::IdentifierNamespace,
                );

                match block {
                    // `package Foo { ... }` scopes the package to the block.
                    Some(block) => {
                        self.package_stack.push(name.clone());
                        self.lexicals.push(HashMap::new());
                        self.enclosing_def.push(symbol);
                        self.visit(block);
                        self.enclosing_def.pop();
                        self.lexicals.pop();
                        self.package_stack.pop();
                    }
                    // `package Foo;` switches the package for the rest of the scope.
                    None => {
                        *self
                            .package_stack
                            .last_mut()
                            .expect("scope stack never empty") = name.clone();
                    }
                }
            }

            NodeKind::Subroutine {
                name,
                name_span,
                body,
                signature,
                ..
            } => {
                let mut pushed = false;
                if let (Some(name), Some(name_span)) = (name, name_span) {
                    let package = self.current_package().to_string();
                    let symbol = self.symbols.subroutine(&package, name);
                    self.define_symbol(&symbol, name, symbol_information::Kind::Method);
                    self.document_definition(&symbol, node.location.start, Some(name));
                    self.add_definition(
                        *name_span,
                        node.location,
                        symbol.clone(),
                        SymbolRole::Definition as i32,
                        SyntaxKind::IdentifierFunctionDefinition,
                    );
                    self.enclosing_def.push(symbol);
                    pushed = true;
                }
                self.visit_callable_body(signature.as_deref(), body);
                if pushed {
                    self.enclosing_def.pop();
                }
            }

            NodeKind::Method {
                name,
                name_span,
                body,
                signature,
                ..
            } => {
                let package = self.current_package().to_string();
                let symbol = self.symbols.subroutine(&package, name);
                self.define_symbol(&symbol, name, symbol_information::Kind::Method);
                self.document_definition(&symbol, node.location.start, Some(name));
                let span = name_span.unwrap_or_else(|| self.name_span(node.location, name));
                self.add_definition(
                    span,
                    node.location,
                    symbol.clone(),
                    SymbolRole::Definition as i32,
                    SyntaxKind::IdentifierFunctionDefinition,
                );
                self.enclosing_def.push(symbol);
                self.visit_callable_body(signature.as_deref(), body);
                self.enclosing_def.pop();
            }

            NodeKind::Class {
                name,
                name_span,
                parents,
                body,
            } => {
                let symbol = self.symbols.package(name);
                self.define_symbol(&symbol, name, symbol_information::Kind::Class);
                self.document_definition(&symbol, node.location.start, None);
                self.add_definition(
                    name_span.unwrap_or_else(|| self.name_span(node.location, name)),
                    node.location,
                    symbol.clone(),
                    SymbolRole::Definition as i32,
                    SyntaxKind::IdentifierNamespace,
                );

                // Reference each parent class named in `:isa(...)`.
                for parent in parents {
                    let parent_symbol = self.symbols.package(parent);
                    self.add_occurrence(
                        self.name_span(node.location, parent),
                        parent_symbol,
                        0,
                        SyntaxKind::IdentifierNamespace,
                    );
                }

                self.package_stack.push(name.clone());
                self.lexicals.push(HashMap::new());
                self.enclosing_def.push(symbol);
                self.visit(body);
                self.enclosing_def.pop();
                self.lexicals.pop();
                self.package_stack.pop();
            }

            NodeKind::VariableDeclaration {
                declarator,
                variable,
                initializer,
                ..
            } => {
                self.declare_variable(declarator, variable);
                if let Some(init) = initializer {
                    self.infer_variable_type(variable, init);
                    self.visit(init);
                }
            }

            NodeKind::VariableListDeclaration {
                declarator,
                variables,
                initializer,
                ..
            } => {
                for variable in variables {
                    self.declare_variable(declarator, variable);
                }
                if let Some(init) = initializer {
                    self.visit(init);
                }
            }

            NodeKind::Variable { sigil, name } => {
                self.reference_variable(node.location, sigil, name);
            }

            // Element and slice access (`$h{k}`, `@h{...}`, `$a[0]`, `@a[...]`)
            // parse as a binary subscript whose left operand is the base
            // variable. The access sigil does not name the container, so resolve
            // the base by the bracket type: `{}` is a hash, `[]` an array.
            NodeKind::Binary { op, left, right }
                if matches!(op.as_str(), "{}" | "[]")
                    && matches!(&left.kind, NodeKind::Variable { .. }) =>
            {
                if let NodeKind::Variable { name, .. } = &left.kind {
                    let container_sigil = if op == "{}" { "%" } else { "@" };
                    self.reference_variable(left.location, container_sigil, name);
                }
                self.visit(right);
            }

            NodeKind::FunctionCall { name, args } => {
                self.reference_subroutine(node.location, name);
                for arg in args {
                    self.visit(arg);
                }
            }

            NodeKind::MethodCall {
                object,
                method,
                args,
            } => {
                self.visit(object);
                let package = self.method_receiver_package(object);
                let symbol = self.symbols.subroutine(&package, method);
                let span = self.name_span(node.location, method);
                self.add_occurrence(span, symbol, 0, SyntaxKind::IdentifierFunction);
                for arg in args {
                    self.visit(arg);
                }
            }

            NodeKind::Assignment { lhs, rhs, .. } => {
                self.infer_variable_type(lhs, rhs);
                self.visit(lhs);
                self.visit(rhs);
            }

            NodeKind::Use { module, args, .. } => {
                let symbol = self.symbols.package(module);
                self.define_symbol(&symbol, module, symbol_information::Kind::Namespace);
                let span = self.name_span(node.location, module);
                self.add_occurrence(
                    span,
                    symbol,
                    SymbolRole::Import as i32,
                    SyntaxKind::IdentifierNamespace,
                );

                // `use constant NAME => ...` and `use constant { A => .., B => .. }`
                // define package-scoped constants (callable like subs).
                if module == "constant" {
                    self.define_constants(node.location, args);
                } else {
                    self.record_imports(module, args);
                }
            }

            _ => self.visit_children(node),
        }
        self.ast_path.pop();
    }

    fn visit_children(&mut self, node: &Node) {
        let mut children = Vec::new();
        node.for_each_child(|child| children.push(child));
        for child in children {
            self.visit(child);
        }
    }

    fn declare_variable(&mut self, declarator: &str, variable: &Node) {
        let NodeKind::Variable { sigil, name } = &variable.kind else {
            // Not a plain variable (e.g. a destructuring target); recurse so any
            // nested variables are still declared.
            self.visit(variable);
            return;
        };

        let key = format!("{sigil}{name}");
        match declarator {
            "my" | "state" => {
                let symbol = self.declare_lexical(key);
                self.add_occurrence(
                    variable.location,
                    symbol,
                    SymbolRole::Definition as i32 | SymbolRole::WriteAccess as i32,
                    SyntaxKind::IdentifierLocal,
                );
            }
            // `field $x` (Perl 5.38 classes) declares a package-scoped instance
            // field, also visible lexically within the class body.
            "field" => {
                let package = self.current_package().to_string();
                let symbol = self.symbols.package_variable(&package, sigil, name);
                self.define_symbol(&symbol, &key, symbol_information::Kind::Field);
                self.lexicals
                    .last_mut()
                    .expect("scope stack never empty")
                    .insert(key, symbol.clone());
                self.add_occurrence(
                    variable.location,
                    symbol,
                    SymbolRole::Definition as i32 | SymbolRole::WriteAccess as i32,
                    SyntaxKind::IdentifierMutableGlobal,
                );
            }
            // `our` and `local` bind a package variable.
            _ => {
                let package = self.current_package().to_string();
                let symbol = self.symbols.package_variable(&package, sigil, name);
                self.define_symbol(
                    &symbol,
                    &format!("{sigil}{name}"),
                    symbol_information::Kind::Variable,
                );
                self.add_occurrence(
                    variable.location,
                    symbol,
                    SymbolRole::Definition as i32 | SymbolRole::WriteAccess as i32,
                    SyntaxKind::IdentifierMutableGlobal,
                );
            }
        }
    }

    /// If `target` is a lexical scalar and `value` is a method call on a bareword
    /// class (`Foo->new`, and other class methods by the same convention),
    /// remember the inferred class so later `$target->method` calls resolve to
    /// it. A reassignment to something else clears any previous inference.
    fn infer_variable_type(&mut self, target: &Node, value: &Node) {
        let NodeKind::Variable { sigil, name } = &target.kind else {
            return;
        };
        if sigil != "$" {
            return;
        }
        let Some(symbol) = self.lookup_lexical(&format!("{sigil}{name}")) else {
            return;
        };
        match constructed_class(value) {
            Some(class) => {
                self.var_types.insert(symbol, class);
            }
            None => {
                self.var_types.remove(&symbol);
            }
        }
    }

    fn reference_variable(&mut self, loc: SourceLocation, sigil: &str, name: &str) {
        let key = format!("{sigil}{name}");
        if let Some(symbol) = self.lookup_lexical(&key) {
            self.add_occurrence(
                loc,
                symbol,
                SymbolRole::ReadAccess as i32,
                SyntaxKind::IdentifierLocal,
            );
            return;
        }

        // Qualified (e.g. `$Foo::bar`) or otherwise unresolved: treat as a
        // package variable in its explicit or current package.
        let (package, bare) = split_qualified(name, self.current_package());
        let symbol = self.symbols.package_variable(&package, sigil, &bare);
        self.add_occurrence(
            loc,
            symbol,
            SymbolRole::ReadAccess as i32,
            SyntaxKind::IdentifierMutableGlobal,
        );
    }

    fn reference_subroutine(&mut self, loc: SourceLocation, name: &str) {
        // An unqualified call imported from a module resolves to that module;
        // otherwise it belongs to its explicit or current package.
        let (package, bare) = match self.imports.get(name) {
            Some(module) if !name.contains("::") => (module.clone(), name.to_string()),
            _ => split_qualified(name, self.current_package()),
        };
        let symbol = self.symbols.subroutine(&package, &bare);
        let span = self.name_span(loc, &bare);
        self.add_occurrence(span, symbol, 0, SyntaxKind::IdentifierFunction);
    }

    /// Visit a subroutine or method body in a fresh lexical scope, first
    /// declaring any signature parameters so body references resolve to them.
    fn visit_callable_body(&mut self, signature: Option<&Node>, body: &Node) {
        self.lexicals.push(HashMap::new());
        if let Some(signature) = signature {
            self.declare_parameters(signature);
        }
        self.visit(body);
        self.lexicals.pop();
    }

    /// Declare the parameters of a `Signature` node as lexicals in the current
    /// scope. Default-value expressions are still visited for references.
    fn declare_parameters(&mut self, signature: &Node) {
        let NodeKind::Signature { parameters } = &signature.kind else {
            return;
        };
        self.ast_path.push(Self::node_span(signature));
        for param in parameters {
            let parameter_loc = Self::node_span(param);
            self.ast_path.push(parameter_loc);
            match &param.kind {
                NodeKind::MandatoryParameter { variable }
                | NodeKind::SlurpyParameter { variable }
                | NodeKind::NamedParameter { variable } => {
                    self.declare_parameter(variable);
                }
                NodeKind::OptionalParameter {
                    variable,
                    default_value,
                } => {
                    self.declare_parameter(variable);
                    self.visit(default_value);
                }
                _ => self.visit(param),
            }
            self.ast_path.pop();
        }
        self.ast_path.pop();
    }

    fn declare_parameter(&mut self, variable: &Node) {
        let NodeKind::Variable { sigil, name } = &variable.kind else {
            self.visit(variable);
            return;
        };
        let symbol = self.declare_lexical(format!("{sigil}{name}"));
        self.add_occurrence(
            variable.location,
            symbol,
            SymbolRole::Definition as i32 | SymbolRole::WriteAccess as i32,
            SyntaxKind::IdentifierParameter,
        );
    }

    /// The package a method call dispatches to, from its receiver: a bareword
    /// names a class directly; `$self`/`$class`/`$proto` mean the enclosing
    /// package; a scalar with an inferred class uses that; everything else falls
    /// back to the current package.
    fn method_receiver_package(&self, object: &Node) -> String {
        match &object.kind {
            NodeKind::Identifier { name } => name.clone(),
            NodeKind::Variable { sigil, name } if sigil == "$" && is_invocant_name(name) => {
                self.current_package().to_string()
            }
            // A scalar whose class was inferred from a constructor assignment
            // resolves to that class; otherwise fall back to the current package.
            NodeKind::Variable { sigil, name } if sigil == "$" => self
                .lookup_lexical(&format!("{sigil}{name}"))
                .and_then(|symbol| self.var_types.get(&symbol).cloned())
                .unwrap_or_else(|| self.current_package().to_string()),
            _ => self.current_package().to_string(),
        }
    }

    /// Record the symbols imported by `use Module LIST`, but only the bareword
    /// names the module actually defines, so a later unqualified call can resolve
    /// to it.
    fn record_imports(&mut self, module: &str, args: &[String]) {
        let Some(defined) = self.exports.get(module) else {
            return;
        };
        for name in import_names(args) {
            if defined.contains(&name) {
                self.imports.insert(name, module.to_string());
            }
        }
    }

    /// Define the constants introduced by `use constant`, from the flattened
    /// bareword/value list the parser produces.
    fn define_constants(&mut self, loc: SourceLocation, args: &[String]) {
        let package = self.current_package().to_string();
        for name in constant_names(args) {
            let symbol = self.symbols.subroutine(&package, name);
            self.define_symbol(&symbol, name, symbol_information::Kind::Constant);
            self.add_occurrence(
                self.name_span(loc, name),
                symbol,
                SymbolRole::Definition as i32,
                SyntaxKind::IdentifierConstant,
            );
        }
    }
}

/// Extract constant names from the flattened `use constant` argument list.
///
/// The parser tokenises the arguments, so the single form arrives as
/// `["PI", "3.14"]` and the hash form as
/// `["{", "RED", "=>", "1", ",", "GREEN", "=>", "2", "}"]`. After dropping the
/// punctuation tokens, names and values alternate, so the names are at the even
/// positions.
fn constant_names(args: &[String]) -> Vec<&str> {
    let meaningful: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .filter(|a| !matches!(*a, "{" | "}" | "=>" | ","))
        .collect();
    meaningful
        .into_iter()
        .step_by(2)
        .filter(|s| is_identifier(s))
        .collect()
}

/// Extract the bareword names imported by `use Module LIST`. Handles both the
/// `qw(...)` form (a single token the parser leaves intact) and quoted lists
/// (`'a', 'b'`). Non-identifier entries such as `:tags` or `$scalars` are
/// skipped.
fn import_names(args: &[String]) -> Vec<String> {
    let mut names = Vec::new();
    for arg in args {
        if let Some(inner) = strip_qw(arg) {
            names.extend(inner.split_whitespace().map(str::to_string));
        } else {
            let trimmed = arg.trim_matches(['\'', '"', '&']);
            names.push(trimmed.to_string());
        }
    }
    names.retain(|n| is_identifier(n));
    names
}

/// If `arg` is a `qw`-delimited list, return its inner text. Recognises the
/// common bracket and slash delimiters.
fn strip_qw(arg: &str) -> Option<&str> {
    let rest = arg.strip_prefix("qw")?;
    let mut chars = rest.chars();
    let open = chars.next()?;
    let close = match open {
        '(' => ')',
        '[' => ']',
        '{' => '}',
        '<' => '>',
        c => c,
    };
    rest[1..].strip_suffix(close)
}

fn is_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Conventional names for the invocant of a Perl method, which dispatch to the
/// enclosing package.
fn is_invocant_name(name: &str) -> bool {
    matches!(name, "self" | "class" | "proto")
}

/// The class a value is assumed to have from a method call on a bareword
/// receiver (`Class->method(...)`). Such calls are usually constructors, so we
/// treat the result as a `Class` instance -- a heuristic a non-constructor class
/// method will defeat.
fn constructed_class(value: &Node) -> Option<String> {
    let NodeKind::MethodCall { object, .. } = &value.kind else {
        return None;
    };
    match &object.kind {
        NodeKind::Identifier { name } => Some(name.clone()),
        _ => None,
    }
}

/// Split a possibly `Pkg::Sub`-qualified name into (package, bare_name). When
/// unqualified, the supplied default package is used.
fn split_qualified(name: &str, default_package: &str) -> (String, String) {
    match name.rsplit_once("::") {
        Some((package, bare)) if !package.is_empty() => (package.to_string(), bare.to_string()),
        _ => (default_package.to_string(), name.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index(source: &str) -> Document {
        index_with_exports(source, &Exports::new())
    }

    fn index_with_exports(source: &str, exports: &Exports) -> Document {
        let builder = SymbolBuilder::new("test-dist", "0.1.0");
        DocumentIndexer::index(source, "test.pl", builder, exports).expect("should index")
    }

    /// Find the first occurrence whose range starts at (line, character).
    fn occ_at(doc: &Document, line: i32, character: i32) -> &Occurrence {
        doc.occurrences
            .iter()
            .find(|o| o.range.first() == Some(&line) && o.range.get(1) == Some(&character))
            .unwrap_or_else(|| panic!("no occurrence at {line}:{character}"))
    }

    #[test]
    fn package_declaration_is_defined() {
        let doc = index("package Foo::Bar;\n");
        let occ = occ_at(&doc, 0, 8);
        assert_eq!(occ.symbol, "scip-perl cpan test-dist 0.1.0 Foo/Bar/");
        assert_eq!(occ.symbol_roles, SymbolRole::Definition as i32);
        assert!(doc
            .symbols
            .iter()
            .any(|s| s.symbol == "scip-perl cpan test-dist 0.1.0 Foo/Bar/"));
    }

    #[test]
    fn subroutine_definition_is_scoped_to_package() {
        let doc = index("package Foo;\nsub bar { 1 }\n");
        let occ = occ_at(&doc, 1, 4);
        assert_eq!(occ.symbol, "scip-perl cpan test-dist 0.1.0 Foo/bar().");
        assert_eq!(occ.symbol_roles, SymbolRole::Definition as i32);
    }

    #[test]
    fn lexical_variable_references_resolve_to_same_local() {
        let doc = index("my $x = 1;\nmy $y = $x;\n");
        let decl = occ_at(&doc, 0, 3);
        let usage = occ_at(&doc, 1, 8);
        assert_eq!(decl.symbol, usage.symbol);
        assert!(decl.symbol.starts_with("local "));
        assert_eq!(
            decl.symbol_roles,
            SymbolRole::Definition as i32 | SymbolRole::WriteAccess as i32
        );
        assert_eq!(usage.symbol_roles, SymbolRole::ReadAccess as i32);
    }

    #[test]
    fn hash_element_access_resolves_to_declared_hash() {
        // `$args{key}` accesses the lexical `%args`, not a package `$args`.
        let doc = index("my %args = (k => 1);\nmy $v = $args{k};\n");
        let decl = occ_at(&doc, 0, 3); // `%args`
        let usage = occ_at(&doc, 1, 8); // `$args` in `$args{k}`
        assert_eq!(decl.symbol, usage.symbol);
        assert!(decl.symbol.starts_with("local "));
        assert_eq!(usage.symbol_roles, SymbolRole::ReadAccess as i32);
    }

    #[test]
    fn array_element_access_resolves_to_declared_array() {
        // `$nums[0]` accesses the lexical `@nums`.
        let doc = index("my @nums = (1, 2);\nmy $first = $nums[0];\n");
        let decl = occ_at(&doc, 0, 3); // `@nums`
        let usage = occ_at(&doc, 1, 12); // `$nums` in `$nums[0]`
        assert_eq!(decl.symbol, usage.symbol);
        assert!(decl.symbol.starts_with("local "));
    }

    #[test]
    fn hash_slice_access_resolves_to_declared_hash() {
        // `@args{...}` is a hash slice of the lexical `%args`.
        let doc = index("my %args = (a => 1, b => 2);\nmy @vals = @args{qw/a b/};\n");
        let decl = occ_at(&doc, 0, 3); // `%args`
        let usage = occ_at(&doc, 1, 11); // `@args` in `@args{...}`
        assert_eq!(decl.symbol, usage.symbol);
        assert!(decl.symbol.starts_with("local "));
    }

    #[test]
    fn list_declaration_declares_each_lexical() {
        let doc = index("my ($a, $b) = (1, 2);\n");
        let a = occ_at(&doc, 0, 4);
        let b = occ_at(&doc, 0, 8);
        assert!(a.symbol.starts_with("local "));
        assert!(b.symbol.starts_with("local "));
        assert_ne!(a.symbol, b.symbol);
    }

    #[test]
    fn our_variable_is_a_package_symbol() {
        let doc = index("package Foo;\nour $VERSION = '1';\n");
        let occ = occ_at(&doc, 1, 4);
        assert_eq!(occ.symbol, "scip-perl cpan test-dist 0.1.0 Foo/$VERSION.");
    }

    #[test]
    fn use_statement_is_an_import() {
        let doc = index("use Foo::Bar;\n");
        let occ = occ_at(&doc, 0, 4);
        assert_eq!(occ.symbol, "scip-perl cpan test-dist 0.1.0 Foo/Bar/");
        assert_eq!(occ.symbol_roles, SymbolRole::Import as i32);
    }

    #[test]
    fn qualified_function_call_resolves_to_named_package() {
        let doc = index("Foo::Bar::baz();\n");
        // The occurrence is narrowed onto the bare `baz`, at column 10.
        let occ = occ_at(&doc, 0, 10);
        assert_eq!(occ.symbol, "scip-perl cpan test-dist 0.1.0 Foo/Bar/baz().");
        assert_eq!(occ.symbol_roles, 0);
    }

    #[test]
    fn collect_exports_records_subs_per_package() {
        let mut exports = Exports::new();
        collect_exports("package Foo;\nsub bar { }\nsub baz { }\n", &mut exports);
        let foo: std::collections::BTreeSet<_> = exports
            .get("Foo")
            .unwrap()
            .iter()
            .map(String::as_str)
            .collect();
        assert_eq!(foo, ["bar", "baz"].into_iter().collect());
    }

    #[test]
    fn imported_call_resolves_to_defining_module() {
        let mut exports = Exports::new();
        exports.insert(
            "List::Util".to_string(),
            ["sum", "max"].into_iter().map(String::from).collect(),
        );
        let doc = index_with_exports(
            "use List::Util qw(sum max);\nmy $t = sum(1, 2);\n",
            &exports,
        );
        let occ = occ_at(&doc, 1, 8); // `sum` call
        assert_eq!(
            occ.symbol,
            "scip-perl cpan test-dist 0.1.0 List/Util/sum()."
        );
    }

    #[test]
    fn unimported_call_stays_in_current_package() {
        // `max` is not in the import list, so it is not resolved to the module.
        let mut exports = Exports::new();
        exports.insert(
            "List::Util".to_string(),
            ["sum", "max"].into_iter().map(String::from).collect(),
        );
        let doc = index_with_exports("use List::Util qw(sum);\nmy $m = max(1, 2);\n", &exports);
        let occ = occ_at(&doc, 1, 8); // `max` call
        assert_eq!(occ.symbol, "scip-perl cpan test-dist 0.1.0 main/max().");
    }

    #[test]
    fn index_round_trips_through_protobuf() {
        use protobuf::Message;

        let builder = SymbolBuilder::new("d", "1");
        let doc =
            DocumentIndexer::index("sub f { 1 }\n", "f.pl", builder, &Exports::new()).unwrap();
        let bytes = doc.write_to_bytes().unwrap();
        let decoded = Document::parse_from_bytes(&bytes).unwrap();
        assert_eq!(decoded.relative_path, "f.pl");
        assert_eq!(decoded.language, "perl");
        assert!(!decoded.occurrences.is_empty());
    }

    fn symbol_kind(doc: &Document, symbol: &str) -> symbol_information::Kind {
        doc.symbols
            .iter()
            .find(|s| s.symbol == symbol)
            .unwrap_or_else(|| panic!("no symbol {symbol}"))
            .kind
            .enum_value()
            .unwrap()
    }

    #[test]
    fn bareword_method_call_resolves_to_receiver_class() {
        let doc = index("my $g = Greeter->new();\n");
        // `new` is narrowed onto the method name within `Greeter->new()`.
        let occ = doc
            .occurrences
            .iter()
            .find(|o| o.symbol.ends_with("Greeter/new()."))
            .expect("method resolved to Greeter");
        assert_eq!(occ.symbol, "scip-perl cpan test-dist 0.1.0 Greeter/new().");
        assert_eq!(occ.symbol_roles, 0);
    }

    #[test]
    fn variable_method_call_falls_back_to_current_package() {
        let doc = index("package Foo;\n$obj->run();\n");
        let occ = doc
            .occurrences
            .iter()
            .find(|o| o.symbol.ends_with("run()."))
            .expect("method occurrence");
        assert_eq!(occ.symbol, "scip-perl cpan test-dist 0.1.0 Foo/run().");
    }

    #[test]
    fn constructor_assignment_resolves_method_to_class() {
        let doc = index("my $obj = Widget->new;\n$obj->draw();\n");
        let occ = doc
            .occurrences
            .iter()
            .find(|o| o.symbol.ends_with("draw()."))
            .expect("method occurrence");
        assert_eq!(occ.symbol, "scip-perl cpan test-dist 0.1.0 Widget/draw().");
    }

    #[test]
    fn reassignment_clears_inferred_class() {
        // After reassigning `$obj` to a non-constructor value, the earlier
        // inference must not persist.
        let doc = index("package App;\nmy $obj = Widget->new;\n$obj = 5;\n$obj->draw();\n");
        let occ = doc
            .occurrences
            .iter()
            .find(|o| o.symbol.ends_with("draw()."))
            .expect("method occurrence");
        assert_eq!(occ.symbol, "scip-perl cpan test-dist 0.1.0 App/draw().");
    }

    #[test]
    fn signature_parameters_resolve_in_body() {
        let doc = index("sub add ($a, $b) { return $a + $b; }\n");
        let decl = occ_at(&doc, 0, 9); // `$a` in the signature
        let usage = occ_at(&doc, 0, 26); // `$a` in the body
        assert!(decl.symbol.starts_with("local "));
        assert_eq!(decl.symbol, usage.symbol);
        assert_eq!(
            decl.symbol_roles,
            SymbolRole::Definition as i32 | SymbolRole::WriteAccess as i32
        );
        assert_eq!(usage.symbol_roles, SymbolRole::ReadAccess as i32);
    }

    #[test]
    fn class_declaration_is_defined_and_scopes_subs() {
        let doc = index("class Point {\n    method origin { }\n}\n");
        let class_symbol = "scip-perl cpan test-dist 0.1.0 Point/";
        assert_eq!(
            symbol_kind(&doc, class_symbol),
            symbol_information::Kind::Class
        );
        assert!(doc
            .symbols
            .iter()
            .any(|s| s.symbol == "scip-perl cpan test-dist 0.1.0 Point/origin()."));
    }

    #[test]
    fn class_parent_is_referenced() {
        let doc = index("class Dog :isa(Animal) { }\n");
        assert!(doc
            .occurrences
            .iter()
            .any(|o| o.symbol == "scip-perl cpan test-dist 0.1.0 Animal/" && o.symbol_roles == 0));
    }

    #[test]
    fn field_declaration_is_a_field_symbol() {
        let doc = index("class Point {\n    field $x;\n}\n");
        let symbol = "scip-perl cpan test-dist 0.1.0 Point/$x.";
        assert_eq!(symbol_kind(&doc, symbol), symbol_information::Kind::Field);
    }

    #[test]
    fn use_constant_single_defines_constant() {
        let doc = index("use constant PI => 3.14;\n");
        let symbol = "scip-perl cpan test-dist 0.1.0 main/PI().";
        assert_eq!(
            symbol_kind(&doc, symbol),
            symbol_information::Kind::Constant
        );
        assert!(doc
            .occurrences
            .iter()
            .any(|o| o.symbol == symbol && o.symbol_roles == SymbolRole::Definition as i32));
    }

    #[test]
    fn use_constant_hash_defines_each_constant() {
        let doc = index("use constant { RED => 1, GREEN => 2 };\n");
        for name in ["RED", "GREEN"] {
            let symbol = format!("scip-perl cpan test-dist 0.1.0 main/{name}().");
            assert_eq!(
                symbol_kind(&doc, &symbol),
                symbol_information::Kind::Constant,
                "{name} should be a constant"
            );
        }
    }

    #[test]
    fn constant_names_handles_both_forms() {
        assert_eq!(constant_names(&["PI".into(), "3.14".into()]), vec!["PI"]);
        assert_eq!(
            constant_names(&[
                "{".into(),
                "RED".into(),
                "=>".into(),
                "1".into(),
                ",".into(),
                "GREEN".into(),
                "=>".into(),
                "2".into(),
                "}".into(),
            ]),
            vec!["RED", "GREEN"]
        );
    }

    fn documentation(doc: &Document, symbol: &str) -> Vec<String> {
        doc.symbols
            .iter()
            .find(|s| s.symbol == symbol)
            .unwrap_or_else(|| panic!("no symbol {symbol}"))
            .documentation
            .clone()
    }

    #[test]
    fn self_method_call_resolves_to_enclosing_package() {
        let doc = index("package Foo;\nsub bar { my $self = shift; $self->baz(); }\n");
        let occ = doc
            .occurrences
            .iter()
            .find(|o| o.symbol.ends_with("baz()."))
            .expect("baz occurrence");
        assert_eq!(occ.symbol, "scip-perl cpan test-dist 0.1.0 Foo/baz().");
    }

    #[test]
    fn class_method_call_resolves_to_enclosing_package() {
        let doc = index("package Foo;\nsub new { my $class = shift; $class->init(); }\n");
        let occ = doc
            .occurrences
            .iter()
            .find(|o| o.symbol.ends_with("init()."))
            .expect("init occurrence");
        assert_eq!(occ.symbol, "scip-perl cpan test-dist 0.1.0 Foo/init().");
    }

    #[test]
    fn doc_comment_attaches_to_subroutine() {
        let doc = index("# Adds two numbers.\n# Returns the sum.\nsub add { }\n");
        let symbol = "scip-perl cpan test-dist 0.1.0 main/add().";
        assert_eq!(
            documentation(&doc, symbol),
            vec!["Adds two numbers.\nReturns the sum.".to_string()]
        );
    }

    #[test]
    fn doc_comment_skips_blank_line_before_definition() {
        let doc = index("# A package.\n\npackage Foo;\n");
        let symbol = "scip-perl cpan test-dist 0.1.0 Foo/";
        assert_eq!(documentation(&doc, symbol), vec!["A package.".to_string()]);
    }

    #[test]
    fn double_hash_doc_comment_is_stripped() {
        let doc = index("## A method.\nsub m { }\n");
        let symbol = "scip-perl cpan test-dist 0.1.0 main/m().";
        assert_eq!(documentation(&doc, symbol), vec!["A method.".to_string()]);
    }

    #[test]
    fn unrelated_code_above_is_not_treated_as_doc() {
        let doc = index("my $x = 1;\nsub f { }\n");
        let symbol = "scip-perl cpan test-dist 0.1.0 main/f().";
        assert!(documentation(&doc, symbol).is_empty());
    }

    fn occ_for<'d>(doc: &'d Document, symbol: &str) -> &'d Occurrence {
        doc.occurrences
            .iter()
            .find(|o| o.symbol == symbol)
            .unwrap_or_else(|| panic!("no occurrence for {symbol}"))
    }

    #[test]
    fn definition_occurrence_has_full_enclosing_range() {
        let doc = index("sub f {\n    1;\n}\n");
        let occ = occ_for(&doc, "scip-perl cpan test-dist 0.1.0 main/f().");
        // Name range is just `f`; the enclosing range spans the whole sub.
        assert_eq!(occ.range, vec![0, 4, 0, 5]);
        assert_eq!(occ.enclosing_range, vec![0, 0, 2, 1]);
    }

    #[test]
    fn occurrences_have_enclosing_ranges() {
        let doc = index("sub caller {\n    my $value = 1;\n    target($value + 1);\n}\n");
        let call = occ_for(&doc, "scip-perl cpan test-dist 0.1.0 main/target().");
        assert_eq!(call.enclosing_range, vec![2, 4, 2, 22]);

        let reference = doc
            .occurrences
            .iter()
            .find(|occ| {
                occ.symbol == "local 0" && occ.symbol_roles == SymbolRole::ReadAccess as i32
            })
            .expect("$value reference");
        assert_eq!(reference.enclosing_range, vec![2, 11, 2, 21]);

        let definition = occ_for(&doc, "local 0");
        assert_eq!(definition.enclosing_range, vec![1, 4, 1, 17]);
    }

    #[test]
    fn nested_members_record_enclosing_symbol() {
        let doc = index("class Point {\n    field $x;\n    method m { }\n}\n");
        let class = "scip-perl cpan test-dist 0.1.0 Point/";
        let field = doc
            .symbols
            .iter()
            .find(|s| s.symbol == "scip-perl cpan test-dist 0.1.0 Point/$x.")
            .unwrap();
        let method = doc
            .symbols
            .iter()
            .find(|s| s.symbol == "scip-perl cpan test-dist 0.1.0 Point/m().")
            .unwrap();
        assert_eq!(field.enclosing_symbol, class);
        assert_eq!(method.enclosing_symbol, class);
    }

    #[test]
    fn top_level_definition_has_no_enclosing_symbol() {
        let doc = index("sub f { }\n");
        let f = doc
            .symbols
            .iter()
            .find(|s| s.symbol == "scip-perl cpan test-dist 0.1.0 main/f().")
            .unwrap();
        assert_eq!(f.enclosing_symbol, "");
    }

    #[test]
    fn pod_documents_subroutine() {
        let doc = index("=head2 add\n\nAdds numbers.\n\n=cut\n\nsub add { }\n");
        let symbol = "scip-perl cpan test-dist 0.1.0 main/add().";
        assert_eq!(
            documentation(&doc, symbol),
            vec!["Adds numbers.".to_string()]
        );
    }

    #[test]
    fn comment_takes_precedence_over_pod() {
        let doc = index("=head2 add\n\nFrom POD.\n\n=cut\n\n# From comment.\nsub add { }\n");
        let symbol = "scip-perl cpan test-dist 0.1.0 main/add().";
        assert_eq!(
            documentation(&doc, symbol),
            vec!["From comment.".to_string()]
        );
    }

    #[test]
    fn pod_attaches_to_matching_package() {
        let src = "package Foo;\n=head2 add\n\nFoo add.\n\n=cut\nsub add { }\n\
                   package Bar;\n=head2 add\n\nBar add.\n\n=cut\nsub add { }\n";
        let doc = index(src);
        assert_eq!(
            documentation(&doc, "scip-perl cpan test-dist 0.1.0 Foo/add()."),
            vec!["Foo add.".to_string()]
        );
        assert_eq!(
            documentation(&doc, "scip-perl cpan test-dist 0.1.0 Bar/add()."),
            vec!["Bar add.".to_string()]
        );
    }

    #[test]
    fn file_level_pod_does_not_leak_into_later_package() {
        // POD for `main::helper` must not attach to `Foo::helper`, which has no
        // POD of its own.
        let src = "=head2 helper\n\nMain helper.\n\n=cut\nsub helper { }\n\
                   package Foo;\nsub helper { }\n";
        let doc = index(src);
        assert_eq!(
            documentation(&doc, "scip-perl cpan test-dist 0.1.0 main/helper()."),
            vec!["Main helper.".to_string()]
        );
        assert!(documentation(&doc, "scip-perl cpan test-dist 0.1.0 Foo/helper().").is_empty());
    }
}
