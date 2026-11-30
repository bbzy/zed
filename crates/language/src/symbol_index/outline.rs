use super::{
    Document, Import, Kind, Node, Occurrence, Scope, Symbol, SymbolLanguage, named_children,
    qualify,
};
use crate::OutlineConfig;
use std::collections::HashMap;
use streaming_iterator::StreamingIterator as _;

impl Document {
    pub(super) fn visit_outline(&mut self, root: Node<'_>, outline: Option<&OutlineConfig>) {
        let mut declarations = HashMap::new();
        if let Some(outline) = outline {
            let mut cursor = tree_sitter::QueryCursor::new();
            let mut matches = cursor.matches(&outline.query, root, self.text.as_bytes());
            while let Some(found) = matches.next() {
                let item = found
                    .captures()
                    .iter()
                    .find(|capture| capture.index == outline.item_capture_ix);
                if let Some(item) = item {
                    for name in found
                        .captures()
                        .iter()
                        .filter(|capture| capture.index == outline.name_capture_ix)
                    {
                        if identifier(self.source(name.node)) {
                            declarations.entry(item.node.id()).or_insert(name.node);
                        }
                    }
                }
            }
        }

        let mut named_exports = std::collections::HashSet::new();
        let mut pending = vec![(root, 0, 0)];
        while let Some((node, scope, mut function_scope)) = pending.pop() {
            let kind = node.kind();
            match kind {
                "import_statement" if self.language == SymbolLanguage::Python => {
                    for entry in node.children_by_field_name("name", &mut node.walk()) {
                        let module = entry.child_by_field_name("name").unwrap_or(entry);
                        let alias = entry.child_by_field_name("alias").unwrap_or(module);
                        if identifier(self.source(alias)) {
                            self.add_module_alias(scope, module, alias);
                        }
                    }
                }
                "export_specifier" if node.child_by_field_name("alias").is_none() => {
                    if node.parent().and_then(|p| p.parent()).is_some_and(|p| {
                        p.kind() == "export_statement" && p.child_by_field_name("source").is_none()
                    }) && let Some(name) = node.child_by_field_name("name")
                    {
                        named_exports.insert(self.source(name).to_owned());
                    }
                }
                "namespace_import" => {
                    if let (Some(alias), Some(module)) = (
                        node.named_child(0),
                        node.parent()
                            .and_then(|n| n.parent())
                            .and_then(|n| n.child_by_field_name("source")),
                    ) {
                        self.add_module_alias(scope, module, alias);
                    }
                }
                "mod_item" if node.child_by_field_name("body").is_none() => {
                    if let Some(name) = node.child_by_field_name("name") {
                        self.add_module_alias(scope, name, name);
                    }
                }
                "import_specifier" => {
                    let module = node
                        .parent()
                        .and_then(|n| n.parent())
                        .and_then(|n| n.parent())
                        .and_then(|n| n.child_by_field_name("source"));
                    if let (Some(module), Some(name)) = (module, node.child_by_field_name("name")) {
                        self.add_module_import(
                            scope,
                            module,
                            name,
                            node.child_by_field_name("alias"),
                        );
                    }
                }
                "import_from_statement" => {
                    if let Some(module) = node.child_by_field_name("module_name") {
                        for entry in node.children_by_field_name("name", &mut node.walk()) {
                            self.add_module_import(
                                scope,
                                module,
                                entry.child_by_field_name("name").unwrap_or(entry),
                                entry.child_by_field_name("alias"),
                            );
                        }
                    }
                }
                "use_declaration" => {
                    if let Some(argument) = node.child_by_field_name("argument") {
                        let imported = argument
                            .child_by_field_name("path")
                            .filter(|_| argument.kind() == "use_as_clause")
                            .unwrap_or(argument);
                        if let (Some(module), Some(name)) = (
                            imported.child_by_field_name("path"),
                            imported.child_by_field_name("name"),
                        ) {
                            self.add_module_import(
                                scope,
                                module,
                                name,
                                argument.child_by_field_name("alias"),
                            );
                        }
                    }
                }
                _ => {}
            }
            let mut inner = scope;
            let cmake = self.language == SymbolLanguage::CMake;
            let mut name = declarations
                .get(&node.id())
                .copied()
                .filter(|_| kind != "impl_item");
            let category = match kind {
                "class_definition"
                | "class_declaration"
                | "struct_item"
                | "enum_item"
                | "trait_item"
                | "interface_declaration"
                | "enum_declaration" => Kind::Class,
                "mod_item" | "internal_module" => Kind::Namespace,
                "function_item"
                | "function_signature_item"
                | "function_definition"
                | "function_declaration"
                | "generator_function_declaration"
                | "method_definition"
                | "function_def"
                | "macro_def" => {
                    if self.type_owners.contains(&self.scopes[scope].owner) {
                        Kind::Method
                    } else {
                        Kind::Function
                    }
                }
                "type_item" | "type_alias_declaration" => Kind::TypeAlias,
                "field_declaration" | "public_field_definition" => Kind::Field,
                "parameter"
                | "typed_parameter"
                | "typed_default_parameter"
                | "default_parameter"
                | "required_parameter"
                | "optional_parameter" => Kind::Parameter,
                "identifier"
                    if node.parent().is_some_and(|n| {
                        matches!(n.kind(), "parameters" | "formal_parameters")
                    }) =>
                {
                    Kind::Parameter
                }
                _ => self.variable_kind(scope),
            };
            if cmake && matches!(kind, "function_def" | "macro_def" | "normal_command") {
                let command = if kind == "normal_command" {
                    node
                } else {
                    node.named_child(0).unwrap_or(node)
                };
                let arguments = named_children(command).find(|n| n.kind() == "argument_list");
                let command_name = command
                    .named_child(0)
                    .map(|n| self.source(n).to_ascii_lowercase());
                if command_name.as_deref() == Some("include")
                    && let Some(arg) = arguments.and_then(|args| args.named_child(0))
                {
                    let path = self.source(arg).trim_matches('"');
                    if !path.contains('$') && path.ends_with(".cmake") {
                        self.includes.push(path.to_owned());
                    }
                }
                if matches!(
                    command_name.as_deref(),
                    Some(
                        "target_link_libraries"
                            | "target_sources"
                            | "target_include_directories"
                            | "add_dependencies"
                            | "target_compile_definitions"
                    )
                ) && let Some(arg) = arguments.and_then(|args| args.named_child(0))
                    && identifier(self.source(arg))
                {
                    self.occurrences.push(Occurrence {
                        name: self.source(arg).to_owned(),
                        range: arg.byte_range(),
                        scope,
                        receiver: None,
                        arrow: false,
                        arity: None,
                        declaration: None,
                        type_position: false,
                    });
                }
                let defines = kind != "normal_command"
                    || matches!(
                        command_name.as_deref(),
                        Some(
                            "set"
                                | "option"
                                | "add_executable"
                                | "add_library"
                                | "add_custom_target"
                        )
                    );
                name = defines.then(|| arguments?.named_child(0)).flatten();
            } else if name.is_none() {
                name = match kind {
                    "let_declaration" | "parameter" | "required_parameter"
                    | "optional_parameter" => node
                        .child_by_field_name("pattern")
                        .or_else(|| node.child_by_field_name("name")),
                    "assignment" | "named_expression" => node
                        .child_by_field_name("left")
                        .or_else(|| node.child_by_field_name("name")),
                    "variable_declarator" | "default_parameter" | "typed_default_parameter" => {
                        node.child_by_field_name("name")
                    }
                    "typed_parameter" => node.named_child(0),
                    "identifier"
                        if node.parent().is_some_and(|p| {
                            matches!(p.kind(), "parameters" | "formal_parameters")
                        }) =>
                    {
                        Some(node)
                    }
                    "class_definition"
                    | "class_declaration"
                    | "struct_item"
                    | "enum_item"
                    | "trait_item"
                    | "interface_declaration"
                    | "enum_declaration"
                    | "mod_item"
                    | "internal_module"
                    | "function_item"
                    | "function_signature_item"
                    | "function_definition"
                    | "function_declaration"
                    | "generator_function_declaration"
                    | "method_definition"
                    | "type_item"
                    | "type_alias_declaration"
                    | "field_declaration"
                    | "public_field_definition" => node.child_by_field_name("name"),
                    _ => None,
                };
            }
            if let Some(name) = name.filter(|n| identifier(self.source(*n))) {
                let spelling = self.source(name).to_owned();
                let ty = node
                    .child_by_field_name("type")
                    .or_else(|| node.child_by_field_name("return_type"))
                    .or_else(|| {
                        let value = node
                            .child_by_field_name("value")
                            .or_else(|| node.child_by_field_name("right"))?;
                        match value.kind() {
                            "new_expression" => value.child_by_field_name("constructor"),
                            "struct_expression" => value.child_by_field_name("name"),
                            "call" => value
                                .child_by_field_name("function")
                                .filter(|n| n.kind() == "identifier"),
                            _ => None,
                        }
                    })
                    .map(|n| self.source(n).trim_start_matches(':').trim().to_owned())
                    .unwrap_or_default();
                let binding_scope = if kind == "variable_declarator"
                    && node
                        .parent()
                        .is_some_and(|p| p.kind() == "variable_declaration")
                {
                    function_scope
                } else {
                    scope
                };
                self.add_outline_symbol(node, name, category, binding_scope, ty);
                if cmake
                    && category.is_callable()
                    && let Some(symbol) = self.symbols.last_mut()
                {
                    symbol.name.make_ascii_lowercase();
                }
                if category.is_callable() || category.is_type() || category == Kind::Namespace {
                    let owner = if category.is_callable() {
                        self.scopes[scope].owner.clone()
                    } else {
                        qualify(&self.scopes[scope].owner, &spelling)
                    };
                    inner = self.scopes.len();
                    if category.is_callable() {
                        function_scope = inner;
                    }
                    self.scopes.push(Scope {
                        range: node.byte_range(),
                        parent: Some(scope),
                        owner,
                        callable: category.is_callable(),
                    });
                }
            }
            if inner == scope
                && !(kind == "block" && self.language == SymbolLanguage::Python)
                && matches!(
                    kind,
                    "arrow_function"
                        | "closure_expression"
                        | "lambda"
                        | "statement_block"
                        | "block"
                        | "impl_item"
                )
            {
                inner = self.scopes.len();
                if matches!(kind, "arrow_function" | "closure_expression" | "lambda") {
                    function_scope = inner;
                }
                let owner = node
                    .child_by_field_name("type")
                    .filter(|_| kind == "impl_item")
                    .map(|n| self.source(n).to_owned())
                    .unwrap_or_else(|| self.scopes[scope].owner.clone());
                self.scopes.push(Scope {
                    range: node.byte_range(),
                    parent: Some(scope),
                    owner,
                    callable: self.scopes[scope].callable
                        || matches!(kind, "arrow_function" | "closure_expression" | "lambda"),
                });
            }
            if cmake
                && matches!(kind, "function_command" | "macro_command")
                && let Some(args) = named_children(node).find(|c| c.kind() == "argument_list")
            {
                for parameter in named_children(args)
                    .skip(1)
                    .filter(|p| p.kind() == "argument")
                {
                    if identifier(self.source(parameter)) {
                        self.add_outline_symbol(
                            parameter,
                            parameter,
                            Kind::Parameter,
                            scope,
                            String::new(),
                        );
                    }
                }
            }
            if matches!(
                kind,
                "identifier"
                    | "type_identifier"
                    | "field_identifier"
                    | "property_identifier"
                    | "variable"
            ) && !self
                .declaration_ranges
                .contains(&(node.start_byte(), node.end_byte()))
            {
                let parent = node.parent();
                let receiver = parent.and_then(|p| {
                    let member = ["property", "attribute", "field", "name"]
                        .into_iter()
                        .filter_map(|f| p.child_by_field_name(f))
                        .any(|n| n == node);
                    if !member {
                        return None;
                    }
                    ["object", "value", "argument", "path"]
                        .into_iter()
                        .find_map(|f| p.child_by_field_name(f))
                        .map(|n| self.receiver_reference(n))
                });
                let mut name = self.source(node).to_owned();
                if cmake && kind == "identifier" {
                    name.make_ascii_lowercase();
                }
                self.occurrences.push(Occurrence {
                    name,
                    scope: inner,
                    range: node.byte_range(),
                    receiver,
                    arrow: false,
                    arity: (cmake && kind == "identifier").then_some(0),
                    declaration: None,
                    type_position: kind == "type_identifier",
                });
            }
            pending.extend(
                named_children(node)
                    .rev()
                    .map(|child| (child, inner, function_scope)),
            );
        }
        if !named_exports.is_empty() {
            for symbol in &mut self.symbols {
                if symbol.scope == 0 && named_exports.contains(&symbol.name) {
                    symbol.file_local = false;
                }
            }
        }
        self.occurrences.retain(|o| {
            !self
                .declaration_ranges
                .contains(&(o.range.start, o.range.end))
        });
        self.type_owners.clear();
        self.declaration_ranges.clear();
    }
    fn add_outline_symbol(
        &mut self,
        item: Node<'_>,
        name: Node<'_>,
        kind: Kind,
        scope: usize,
        type_name: String,
    ) {
        let range = name.byte_range();
        if !self.declaration_ranges.insert((range.start, range.end)) {
            return;
        }
        let owner = self.scopes[scope].owner.clone();
        let spelling = self.source(name).to_owned();
        if kind.is_type() {
            self.type_owners.insert(qualify(&owner, &spelling));
        }
        let file_local = match self.language {
            SymbolLanguage::Rust => !named_children(item).any(|c| {
                c.kind() == "visibility_modifier" && matches!(self.source(c), "pub" | "pub(crate)")
            }),
            SymbolLanguage::JavaScript | SymbolLanguage::Tsx | SymbolLanguage::TypeScript => {
                let statement = if item.kind() == "variable_declarator" {
                    item.parent().unwrap_or(item)
                } else {
                    item
                };
                !statement
                    .parent()
                    .is_some_and(|p| p.kind() == "export_statement")
            }
            _ => false,
        };
        self.symbols.push(Symbol {
            name: spelling,
            kind,
            range,
            scope,
            owner,
            type_name,
            signature: None,
            method_qualifiers: String::new(),
            arity: None,
            definition: true,
            local: self.scopes[scope].callable
                || (scope != 0 && self.scopes[scope].owner.is_empty()),
            private: false,
            is_static: false,
            file_local,
        });
    }

    fn add_module_alias(&mut self, scope: usize, module: Node<'_>, alias: Node<'_>) {
        self.imports.push(Import {
            path: self.source(module).trim_matches(['\'', '"']).to_owned(),
            alias: self.source(alias).to_owned(),
            wildcard: true,
            scope,
            offset: if self.language == SymbolLanguage::Python {
                alias.start_byte()
            } else {
                0
            },
        });
    }

    fn add_module_import(
        &mut self,
        scope: usize,
        module: Node<'_>,
        name: Node<'_>,
        alias: Option<Node<'_>>,
    ) {
        let path = format!(
            "{}::{}",
            self.source(module).trim_matches(['\'', '"']),
            self.source(name)
        );
        let alias = self.source(alias.unwrap_or(name)).to_owned();
        self.imports.push(Import {
            path,
            alias,
            wildcard: false,
            scope,
            offset: if self.language == SymbolLanguage::Python {
                name.start_byte()
            } else {
                0
            },
        });
    }

    pub(super) fn module_contains(&self, module: &str, target: &Document) -> bool {
        use std::path::{Path, PathBuf};
        let (Some(source), Some(destination)) = (&self.path, &target.path) else {
            return false;
        };
        let source = Path::new(source);
        let destination = Path::new(destination);
        if source.components().next() != destination.components().next() {
            return false;
        }
        let Some(parent) = source.parent() else {
            return false;
        };
        let stem = destination.with_extension("");
        let stem_name = destination.file_stem().and_then(|n| n.to_str());
        let is_module_directory = match self.language {
            SymbolLanguage::Python => stem_name == Some("__init__"),
            SymbolLanguage::Rust => stem_name == Some("mod"),
            SymbolLanguage::JavaScript | SymbolLanguage::Tsx | SymbolLanguage::TypeScript => {
                stem_name == Some("index")
            }
            _ => false,
        };
        let unit = if is_module_directory {
            destination.parent().unwrap_or(&stem)
        } else {
            &stem
        };
        match self.language {
            SymbolLanguage::JavaScript | SymbolLanguage::TypeScript | SymbolLanguage::Tsx
                if module.starts_with('.') =>
            {
                let path = super::normalize_path(&parent.join(module));
                path == destination
                    || &path == unit
                    || matches!(
                        path.extension().and_then(|ext| ext.to_str()),
                        Some("js" | "mjs" | "cjs" | "jsx")
                    ) && path.with_extension("") == unit
            }
            SymbolLanguage::Python => {
                let levels = module.bytes().take_while(|b| *b == b'.').count();
                let path = PathBuf::from(module[levels..].replace('.', "/"));
                if levels == 0 {
                    source
                        .ancestors()
                        .find(|p| p.components().count() == 1)
                        .is_some_and(|root| {
                            root.join(&path) == unit
                                || source.starts_with(root.join("src"))
                                    && root.join("src").join(path) == unit
                        })
                } else {
                    parent
                        .ancestors()
                        .nth(levels - 1)
                        .is_some_and(|base| base.join(path) == unit)
                }
            }
            SymbolLanguage::Rust => {
                let path = module.replace("::", "/");
                if let Some(path) = path.strip_prefix("crate/") {
                    parent
                        .ancestors()
                        .find(|p| p.file_name().is_some_and(|name| name == "src"))
                        .is_some_and(|root| root.join(path) == unit)
                } else if module == "crate" {
                    matches!(
                        destination.file_name().and_then(|n| n.to_str()),
                        Some("lib.rs" | "main.rs")
                    ) && parent
                        .ancestors()
                        .find(|p| p.file_name().is_some_and(|name| name == "src"))
                        == destination.parent()
                } else {
                    unit == parent.join(path.trim_start_matches("self/"))
                }
            }
            _ => false,
        }
    }
}

fn identifier(text: &str) -> bool {
    let mut chars = text.chars();
    chars
        .next()
        .is_some_and(|c| c == '_' || c == '$' || c.is_alphabetic())
        && chars.all(|c| c == '_' || c == '$' || c.is_alphanumeric())
}
