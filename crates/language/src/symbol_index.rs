use crate::{BufferSnapshot, Node};
use std::{
    cell::{Cell, OnceCell, RefCell},
    collections::{BTreeMap, BTreeSet},
    ops::Range,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

#[cfg(test)]
mod tests;

mod cpp;
mod objc;
mod outline;

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize,
)]
pub enum SymbolLanguage {
    Cpp,
    Java,
    Kotlin,
    ObjectiveC,
    Rust,
    Python,
    JavaScript,
    TypeScript,
    Tsx,
    CMake,
}

impl SymbolLanguage {
    pub const ALL: [Self; 10] = [
        Self::Cpp,
        Self::Java,
        Self::Kotlin,
        Self::ObjectiveC,
        Self::Rust,
        Self::Python,
        Self::JavaScript,
        Self::TypeScript,
        Self::Tsx,
        Self::CMake,
    ];

    fn uses_outline(self) -> bool {
        matches!(
            self,
            Self::Rust
                | Self::Python
                | Self::JavaScript
                | Self::TypeScript
                | Self::Tsx
                | Self::CMake
        )
    }

    fn is_c_family(self) -> bool {
        matches!(self, Self::Cpp | Self::ObjectiveC)
    }

    pub fn compatible_with(self, other: Self) -> bool {
        self == other
            || matches!(self, Self::JavaScript | Self::TypeScript | Self::Tsx)
                && matches!(other, Self::JavaScript | Self::TypeScript | Self::Tsx)
            || self.is_c_family() && other.is_c_family()
            || matches!(self, Self::Java | Self::Kotlin)
                && matches!(other, Self::Java | Self::Kotlin)
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Cpp => "C++",
            Self::Rust => "Rust",
            Self::Python => "Python",
            Self::JavaScript => "JavaScript",
            Self::TypeScript => "TypeScript",
            Self::Tsx => "TSX",
            Self::CMake => "CMake",

            Self::Java => "Java",
            Self::Kotlin => "Kotlin",
            Self::ObjectiveC => "Objective-C",
        }
    }

    pub fn for_name(name: &str) -> Option<Self> {
        match name {
            "C++" => Some(Self::Cpp),
            "Rust" => Some(Self::Rust),
            "Python" => Some(Self::Python),
            "JavaScript" => Some(Self::JavaScript),
            "TypeScript" => Some(Self::TypeScript),
            "TSX" => Some(Self::Tsx),
            "CMake" => Some(Self::CMake),

            "Java" => Some(Self::Java),
            "Kotlin" => Some(Self::Kotlin),
            "Objective-C" => Some(Self::ObjectiveC),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub enum Kind {
    Namespace,
    Class,
    Interface,
    Enum,
    TypeAlias,
    Function,
    Method,
    Field,
    Variable,
    Parameter,
    EnumMember,
    UnscopedEnumMember,
    Macro,
}

impl Kind {
    pub fn is_type(self) -> bool {
        matches!(
            self,
            Self::Class | Self::Interface | Self::Enum | Self::TypeAlias
        )
    }

    pub fn is_callable(self) -> bool {
        matches!(self, Self::Function | Self::Method)
    }

    pub fn completion_kind(self) -> lsp::CompletionItemKind {
        match self {
            Self::Namespace => lsp::CompletionItemKind::MODULE,
            Self::Class | Self::TypeAlias => lsp::CompletionItemKind::CLASS,
            Self::Interface => lsp::CompletionItemKind::INTERFACE,
            Self::Enum => lsp::CompletionItemKind::ENUM,
            Self::EnumMember | Self::UnscopedEnumMember => lsp::CompletionItemKind::ENUM_MEMBER,
            Self::Macro => lsp::CompletionItemKind::CONSTANT,
            Self::Function => lsp::CompletionItemKind::FUNCTION,
            Self::Method => lsp::CompletionItemKind::METHOD,
            Self::Field => lsp::CompletionItemKind::FIELD,
            Self::Variable | Self::Parameter => lsp::CompletionItemKind::VARIABLE,
        }
    }
}

#[derive(Clone, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub struct Symbol {
    pub name: String,
    pub kind: Kind,
    pub range: Range<usize>,
    pub scope: usize,
    pub owner: String,
    pub type_name: String,
    pub signature: Option<String>,
    pub method_qualifiers: String,
    pub arity: Option<(usize, Option<usize>)>,
    pub definition: bool,
    pub local: bool,
    pub private: bool,
    pub is_static: bool,
    pub file_local: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub struct Occurrence {
    pub name: String,
    pub range: Range<usize>,
    pub scope: usize,
    pub receiver: Option<String>,
    arrow: bool,
    pub arity: Option<usize>,
    declaration: Option<usize>,
    pub type_position: bool,
}

#[derive(Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub struct Scope {
    pub range: Range<usize>,
    pub parent: Option<usize>,
    pub owner: String,
    pub callable: bool,
}

#[derive(Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub struct Import {
    pub path: String,
    pub alias: String,
    pub wildcard: bool,
    scope: usize,
    offset: usize,
}

#[derive(Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub struct Document {
    pub language: SymbolLanguage,
    pub symbols: Vec<Symbol>,
    pub occurrences: Vec<Occurrence>,
    pub scopes: Vec<Scope>,
    pub imports: Vec<Import>,
    pub package: String,
    #[rkyv(with = rkyv::with::Skip)]
    pub path: Option<String>,
    pub includes: Vec<String>,
    pub bases: Vec<(String, String)>,
    superclasses: BTreeMap<String, String>,
    objc_protocol_edges: BTreeSet<(String, String)>,
    template_parameters: BTreeMap<usize, Vec<(String, String)>>,
    pub excluded: Vec<Range<usize>>,
    pub text: Arc<str>,
    #[rkyv(with = rkyv::with::Skip)]
    declaration_ranges: BTreeSet<(usize, usize)>,
    #[rkyv(with = rkyv::with::Skip)]
    type_owners: BTreeSet<String>,
}

impl BufferSnapshot {
    pub fn is_symbol_identifier(&self, offset: usize) -> bool {
        if offset >= self.len() {
            return false;
        }
        let Some(node) = self
            .symbol_root()
            .and_then(|root| root.descendant_for_byte_range(offset, offset + 1))
        else {
            return false;
        };
        node.kind().ends_with("identifier")
            && node.byte_range().contains(&offset)
            && !std::iter::successors(Some(node), |n| n.parent()).any(|n| {
                let kind = n.kind();
                kind == "preproc_include"
                    || kind.contains("comment")
                    || kind.contains("string")
                    || kind.contains("literal")
            })
    }
    fn symbol_root(&self) -> Option<Node<'_>> {
        if !self.syntax.is_parsed_for_version(self.version()) {
            return None;
        }
        let language = self.language()?;
        self.syntax_layers()
            .find(|layer| {
                layer.language.id() == language.id() && layer.node().byte_range() == (0..self.len())
            })
            .map(|layer| layer.node())
    }

    pub fn symbol_index(&self) -> Option<Document> {
        let language = self.language()?;
        let language_kind = SymbolLanguage::for_name(language.name().as_ref())?;
        let root = self.symbol_root()?;
        Some(Document::extract_with_grammar(
            language_kind,
            self.text().into(),
            root,
            language.grammar()?,
        ))
    }
}

impl Document {
    pub fn extract_with_grammar(
        language: SymbolLanguage,
        text: Arc<str>,
        root: Node<'_>,
        grammar: &crate::Grammar,
    ) -> Self {
        Self::extract_document(language, text, root, grammar.outline_config.as_ref())
    }
    pub fn extract(language: SymbolLanguage, text: Arc<str>, root: Node<'_>) -> Self {
        Self::extract_document(language, text, root, None)
    }
    fn extract_document(
        language: SymbolLanguage,
        text: Arc<str>,
        root: Node<'_>,
        outline: Option<&crate::OutlineConfig>,
    ) -> Self {
        if language == SymbolLanguage::ObjectiveC
            && let Some(tree) = objc::cpp_tree(root, &text)
        {
            let mut document = Self::extract(SymbolLanguage::Cpp, text, tree.root_node());
            document.language = language;
            return document;
        }
        let mut document = Self {
            language,
            symbols: Vec::new(),
            occurrences: Vec::new(),
            scopes: vec![Scope {
                range: 0..text.len(),
                parent: None,
                owner: String::new(),
                callable: false,
            }],
            imports: Vec::new(),
            package: String::new(),
            path: None,
            includes: Vec::new(),
            bases: Vec::new(),
            superclasses: BTreeMap::new(),
            objc_protocol_edges: BTreeSet::new(),
            template_parameters: BTreeMap::new(),
            excluded: Vec::new(),
            text,
            declaration_ranges: BTreeSet::new(),
            type_owners: BTreeSet::new(),
        };
        if language.uses_outline() {
            document.visit_outline(root, outline);
            return document;
        }
        let recovered = (language == SymbolLanguage::Cpp)
            .then(|| cpp::recover_annotations(root, &document.text))
            .flatten();
        let root = recovered.as_ref().map_or(root, |tree| tree.root_node());
        let mut pending = vec![(root, 0, 0)];
        while let Some((node, scope, depth)) = pending.pop() {
            if depth <= 256 {
                document.visit(node, scope, depth, &mut pending);
            }
        }
        document.occurrences.retain(|occurrence| {
            !document
                .declaration_ranges
                .contains(&(occurrence.range.start, occurrence.range.end))
        });
        document.declaration_ranges.clear();
        document.type_owners.clear();
        document
    }

    pub fn valid_archive(&self) -> bool {
        let valid_range = |range: &Range<usize>| {
            range.start <= range.end
                && self.text.is_char_boundary(range.start)
                && self.text.is_char_boundary(range.end)
        };
        !self.scopes.is_empty()
            && self.scopes.iter().enumerate().all(|(index, scope)| {
                valid_range(&scope.range) && scope.parent.is_none_or(|parent| parent < index)
            })
            && self.imports.iter().all(|import| {
                import.scope < self.scopes.len() && self.text.is_char_boundary(import.offset)
            })
            && self
                .symbols
                .iter()
                .all(|symbol| valid_range(&symbol.range) && symbol.scope < self.scopes.len())
            && self.occurrences.iter().all(|occurrence| {
                valid_range(&occurrence.range)
                    && occurrence.scope < self.scopes.len()
                    && occurrence
                        .declaration
                        .is_none_or(|symbol| symbol < self.symbols.len())
            })
            && self.excluded.iter().all(valid_range)
    }

    pub fn memory_cost(&self) -> usize {
        self.text.len()
            + self
                .symbols
                .iter()
                .map(|symbol| {
                    std::mem::size_of::<Symbol>()
                        + symbol.name.len()
                        + symbol.owner.len()
                        + symbol.type_name.len()
                        + symbol.signature.as_ref().map_or(0, String::len)
                        + symbol.method_qualifiers.capacity()
                })
                .sum::<usize>()
            + self
                .occurrences
                .iter()
                .map(|occurrence| {
                    std::mem::size_of::<Occurrence>()
                        + occurrence.name.len()
                        + occurrence.receiver.as_ref().map_or(0, String::len)
                })
                .sum::<usize>()
            + self.scopes.capacity() * std::mem::size_of::<Scope>()
            + self
                .scopes
                .iter()
                .map(|scope| scope.owner.capacity())
                .sum::<usize>()
            + self.symbols.capacity().saturating_sub(self.symbols.len())
                * std::mem::size_of::<Symbol>()
            + self
                .occurrences
                .capacity()
                .saturating_sub(self.occurrences.len())
                * std::mem::size_of::<Occurrence>()
            + self.imports.capacity() * std::mem::size_of::<Import>()
            + self
                .imports
                .iter()
                .map(|import| import.path.capacity() + import.alias.capacity())
                .sum::<usize>()
            + self.includes.capacity() * std::mem::size_of::<String>()
            + self.includes.iter().map(String::capacity).sum::<usize>()
            + self
                .template_parameters
                .values()
                .map(|parameters| {
                    parameters.capacity() * std::mem::size_of::<(String, String)>()
                        + parameters
                            .iter()
                            .map(|(name, default)| name.capacity() + default.capacity())
                            .sum::<usize>()
                })
                .sum::<usize>()
            + self
                .superclasses
                .iter()
                .map(|(name, base)| {
                    std::mem::size_of::<(String, String)>() + name.capacity() + base.capacity()
                })
                .sum::<usize>()
            + self.bases.capacity() * std::mem::size_of::<(String, String)>()
            + self
                .bases
                .iter()
                .map(|(derived, base)| derived.capacity() + base.capacity())
                .sum::<usize>()
            + self
                .type_owners
                .iter()
                .map(|owner| 32 + owner.capacity())
                .sum::<usize>()
            + self.excluded.capacity() * std::mem::size_of::<Range<usize>>()
            + self.package.capacity()
            + self.path.as_ref().map_or(0, String::capacity)
            + self.declaration_ranges.len() * 32
    }

    pub fn scope_at(&self, offset: usize) -> usize {
        self.scopes
            .iter()
            .enumerate()
            .rev()
            .find(|(_, scope)| scope.range.start <= offset && offset <= scope.range.end)
            .map_or(0, |(index, _)| index)
    }

    pub fn occurrence_at(&self, offset: usize) -> Option<Occurrence> {
        if let Some((declaration, symbol)) = self
            .symbols
            .iter()
            .enumerate()
            .find(|(_, symbol)| symbol.range.start <= offset && offset <= symbol.range.end)
        {
            return Some(Occurrence {
                name: symbol.name.clone(),
                range: symbol.range.clone(),
                scope: symbol.scope,
                receiver: (!symbol.local && !symbol.owner.is_empty()).then(|| symbol.owner.clone()),
                arity: None,
                arrow: false,
                declaration: Some(declaration),
                type_position: symbol.kind.is_type(),
            });
        }
        self.occurrences
            .iter()
            .find(|occurrence| occurrence.range.start <= offset && offset <= occurrence.range.end)
            .cloned()
    }

    pub fn completion_context(&self, offset: usize) -> Option<(Range<usize>, Occurrence)> {
        if !self.text.is_char_boundary(offset)
            || self
                .excluded
                .iter()
                .any(|range| range.start <= offset && offset <= range.end)
        {
            return None;
        }
        let prefix = self.text.get(..offset)?;
        let start = prefix
            .char_indices()
            .rev()
            .take_while(|(_, character)| identifier_character(*character))
            .last()
            .map_or(offset, |(index, _)| index);
        let before = prefix.get(..start)?.trim_end();
        let end = self
            .text
            .get(offset..)?
            .char_indices()
            .take_while(|(_, character)| identifier_character(*character))
            .last()
            .map_or(offset, |(index, character)| {
                offset + index + character.len_utf8()
            });
        let receiver = if let Some((separator, before)) =
            ["->", "::", "."].into_iter().find_map(|separator| {
                before
                    .strip_suffix(separator)
                    .map(|before| (separator, before))
            }) {
            let before = before.trim_end();
            let receiver = before
                .char_indices()
                .rev()
                .take_while(|(_, character)| {
                    identifier_character(*character) || *character == ':' || *character == '.'
                })
                .last()
                .map(|(index, _)| {
                    if self.language.is_c_family() {
                        before[index..].to_owned()
                    } else {
                        normalize(&before[index..])
                    }
                });
            match receiver {
                _ if separator == "::"
                    && self.language.is_c_family()
                    && receiver.as_deref().is_none_or(|receiver| {
                        matches!(
                            receiver,
                            ":" | "return"
                                | "co_return"
                                | "throw"
                                | "co_yield"
                                | "co_await"
                                | "new"
                                | "delete"
                                | "sizeof"
                                | "alignof"
                                | "case"
                                | "using"
                                | "typename"
                                | "typedef"
                                | "const"
                                | "volatile"
                                | "struct"
                                | "class"
                                | "enum"
                                | "union"
                                | "friend"
                        )
                    }) =>
                {
                    Some("::".to_owned())
                }
                Some(receiver)
                    if receiver
                        .trim_start_matches("::")
                        .starts_with(|character: char| {
                            character.is_alphabetic() || matches!(character, '_' | '$')
                        }) =>
                {
                    Some(receiver)
                }
                _ => return None,
            }
        } else {
            None
        };

        Some((
            start..end,
            Occurrence {
                name: prefix.get(start..)?.to_owned(),
                range: start..offset,
                arrow: before.ends_with("->"),
                scope: self.scope_at(offset),
                receiver,
                arity: None,
                declaration: None,
                type_position: false,
            },
        ))
    }

    fn source(&self, node: Node<'_>) -> &str {
        self.text.get(node.byte_range()).unwrap_or_default()
    }

    fn visit<'tree>(
        &mut self,
        node: Node<'tree>,
        scope: usize,
        depth: usize,
        pending: &mut Vec<(Node<'tree>, usize, usize)>,
    ) {
        if self.language == SymbolLanguage::ObjectiveC
            && self.visit_objc(node, scope, depth, pending)
        {
            return;
        }
        let node_kind = node.kind();
        if self.language.is_c_family()
            && matches!(node_kind, "preproc_def" | "preproc_function_def")
            && let Some(name) = node.child_by_field_name("name")
        {
            self.add_symbol(name, Kind::Macro, 0, String::new(), None, true, None);
        }
        if node_kind == "enumerator"
            && let Some(name) = node.child_by_field_name("name")
            && let Some(enumeration) = node.parent().and_then(|list| list.parent())
        {
            let scoped = enumeration
                .children(&mut enumeration.walk())
                .any(|child| matches!(child.kind(), "class" | "struct"));
            let kind = if scoped {
                Kind::EnumMember
            } else {
                Kind::UnscopedEnumMember
            };
            self.add_symbol(
                name,
                kind,
                scope,
                self.scopes[scope].owner.clone(),
                None,
                true,
                None,
            );
        }
        if node_kind == "preproc_include" {
            if let Some(path) = node.child_by_field_name("path") {
                self.includes
                    .push(self.source(path).trim_matches(['"', '<', '>']).to_owned());
            }
            self.excluded.push(node.byte_range());
            return;
        }
        if self.language == SymbolLanguage::Kotlin && node_kind.contains("string_literal") {
            for child in named_children(node).rev() {
                if matches!(
                    child.kind(),
                    "interpolated_expression" | "interpolated_identifier" | "interpolation"
                ) {
                    pending.push((child, scope, depth + 1));
                } else {
                    self.excluded.push(child.byte_range());
                }
            }
            return;
        }
        if node_kind.contains("comment")
            || node_kind.contains("string")
            || matches!(node_kind, "character_literal" | "char_literal")
        {
            self.excluded.push(node.byte_range());
            return;
        }
        if matches!(node_kind, "package_declaration" | "package_header") {
            self.package = self
                .source(node)
                .trim()
                .trim_start_matches("package")
                .trim()
                .trim_end_matches(';')
                .to_owned();
            return;
        }
        if matches!(
            node_kind,
            "import_declaration" | "import_header" | "using_declaration"
        ) {
            let source = self.source(node).trim().trim_end_matches(';');
            let source = source
                .strip_prefix("import")
                .or_else(|| source.strip_prefix("using"))
                .unwrap_or(source)
                .trim();
            let source = source.strip_prefix("static ").unwrap_or(source);
            let namespace_import = source.starts_with("namespace ");
            let source = source.strip_prefix("namespace ").unwrap_or(source);
            let (path, alias) = source.split_once(" as ").unwrap_or((source, ""));
            let path = normalize(path);
            let wildcard = namespace_import || path.ends_with("::*");
            let path = path.trim_end_matches("::*").to_owned();
            let alias = if alias.is_empty() {
                terminal(&path).to_owned()
            } else {
                alias.trim().to_owned()
            };
            if matches!(self.language, SymbolLanguage::Java | SymbolLanguage::Kotlin) && !wildcard {
                let mut nodes = vec![node];
                while let Some(part) = nodes.pop() {
                    if part.named_child_count() == 0
                        && matches!(
                            part.kind(),
                            "identifier" | "simple_identifier" | "type_identifier"
                        )
                        && (self.source(part) == terminal(&path) || self.source(part) == alias)
                    {
                        self.occurrences.push(Occurrence {
                            name: alias.clone(),
                            range: part.byte_range(),
                            scope,
                            receiver: None,
                            arrow: false,
                            arity: None,
                            declaration: None,
                            type_position: false,
                        });
                    }
                    nodes.extend(named_children(part));
                }
            }
            self.imports.push(Import {
                path,
                alias,
                wildcard,
                scope,
                offset: 0,
            });
            return;
        }

        let mut next_scope = scope;
        let mut owner = self.scopes[scope].owner.clone();
        let type_kind = match node_kind {
            "namespace_definition" => Some(Kind::Namespace),
            "class_specifier" | "struct_specifier" | "union_specifier" | "class_declaration"
            | "object_declaration" | "record_declaration" => Some(Kind::Class),
            "interface_declaration" => Some(Kind::Interface),
            "enum_specifier" | "enum_declaration" => Some(Kind::Enum),
            _ => None,
        };
        if let Some(mut kind) = type_kind {
            if self.language == SymbolLanguage::Kotlin
                && self.source(node).trim_start().starts_with("interface ")
            {
                kind = Kind::Interface;
            }
            if let Some(name) = name_node(node) {
                let name = node
                    .child_by_field_name("name")
                    .filter(|node| node.kind() == "template_type")
                    .unwrap_or(name);
                let name_text = self.source(name).to_owned();
                self.record_template_parameters(node, name);
                let definition = !matches!(
                    node_kind,
                    "class_specifier" | "struct_specifier" | "union_specifier" | "enum_specifier"
                ) || node.child_by_field_name("body").is_some();
                self.add_symbol(name, kind, scope, String::new(), None, definition, None);
                owner = qualify(&owner, &name_text);
                for child in named_children(node).filter(|child| {
                    matches!(
                        child.kind(),
                        "base_class_clause"
                            | "superclass"
                            | "super_interfaces"
                            | "delegation_specifiers"
                            | "delegation_specifier"
                    )
                }) {
                    let first = self.bases.len();
                    self.collect_bases(child, &owner, 0);
                    if child.kind() == "superclass"
                        && let Some((_, base)) = self.bases.get(first)
                    {
                        self.superclasses.insert(owner.clone(), base.clone());
                    }
                }
            }
        }

        let callable = matches!(
            node_kind,
            "function_definition"
                | "method_declaration"
                | "constructor_declaration"
                | "function_declaration"
                | "secondary_constructor"
        ) || (matches!(node_kind, "declaration" | "field_declaration")
            && named_children(node)
                .any(|child| find_declarator(child, "function_declarator").is_some()));
        if callable {
            let declarator = node
                .child_by_field_name("declarator")
                .and_then(|declarator| find_declarator(declarator, "function_declarator"));
            let name = declarator
                .and_then(|declarator| declarator.child_by_field_name("declarator"))
                .and_then(declarator_name)
                .or_else(|| name_node(node));
            if let Some(name) = name {
                let parameters = declarator
                    .and_then(|declarator| declarator.child_by_field_name("parameters"))
                    .or_else(|| node.child_by_field_name("parameters"))
                    .or_else(|| {
                        named_children(node).find(|child| {
                            matches!(
                                child.kind(),
                                "function_value_parameters" | "formal_parameters"
                            )
                        })
                    });
                let mut minimum_arity = 0;
                let mut variadic = false;
                let mut parameter_types: Vec<_> = parameters
                    .into_iter()
                    .flat_map(|parameters| {
                        (0..parameters.child_count())
                            .filter_map(move |index| parameters.child(index))
                    })
                    .filter(|child| {
                        matches!(
                            child.kind(),
                            "parameter_declaration"
                                | "optional_parameter_declaration"
                                | "formal_parameter"
                                | "spread_parameter"
                                | "parameter"
                                | "function_value_parameter"
                                | "variadic_parameter"
                                | "variadic_parameter_declaration"
                                | "..."
                        )
                    })
                    .map(|parameter| {
                        let spread = matches!(
                            parameter.kind(),
                            "spread_parameter"
                                | "variadic_parameter"
                                | "variadic_parameter_declaration"
                                | "..."
                        );
                        variadic |= spread;
                        if !spread
                            && parameter.kind() != "optional_parameter_declaration"
                            && parameter.child_by_field_name("default_value").is_none()
                        {
                            minimum_arity += 1;
                        }
                        self.parameter_signature(parameter)
                    })
                    .collect();
                if self.language.is_c_family() && parameter_types.as_slice() == ["void"] {
                    parameter_types.clear();
                    minimum_arity = 0;
                }
                let body = node.child_by_field_name("body").or_else(|| {
                    named_children(node).find(|child| {
                        matches!(
                            child.kind(),
                            "function_body" | "block" | "compound_statement" | "constructor_body"
                        )
                    })
                });
                let mut kind = if self.type_owners.contains(&owner) {
                    Kind::Method
                } else {
                    Kind::Function
                };
                let explicit_owner = name
                    .parent()
                    .filter(|parent| {
                        matches!(parent.kind(), "qualified_identifier" | "scoped_identifier")
                    })
                    .and_then(|parent| {
                        self.source(parent)
                            .rsplit_once("::")
                            .map(|(owner, _)| normalize(owner))
                    });
                if let Some(explicit_owner) = explicit_owner {
                    owner = if self.language.is_c_family()
                        && !owner.is_empty()
                        && !explicit_owner.starts_with("::")
                        && !explicit_owner.starts_with(&format!("{owner}::"))
                    {
                        qualify(&owner, &explicit_owner)
                    } else {
                        explicit_owner.trim_start_matches("::").to_owned()
                    };
                    kind = Kind::Method;
                }
                let extension = if self.language == SymbolLanguage::Kotlin {
                    named_children(node)
                        .take_while(|child| child.start_byte() < name.start_byte())
                        .find(|child| matches!(child.kind(), "user_type" | "receiver_type"))
                        .map(|child| normalize(self.source(child)))
                } else {
                    None
                };
                if let Some(extension) = extension {
                    owner = extension;
                }
                let type_name = if self.language.is_c_family() {
                    cpp::return_type(self, node, declarator)
                } else {
                    self.type_for(node)
                };
                let mut method_qualifiers = String::new();
                if self.language.is_c_family()
                    && let Some(declarator) = declarator
                {
                    for qualifier in ["const", "volatile", "&", "&&"] {
                        if named_children(declarator).any(|child| {
                            matches!(child.kind(), "type_qualifier" | "ref_qualifier")
                                && self.source(child) == qualifier
                        }) {
                            method_qualifiers.push(' ');
                            method_qualifiers.push_str(qualifier);
                        }
                    }
                }
                self.add_symbol(
                    name,
                    kind,
                    scope,
                    type_name,
                    Some(parameter_types.join(",")),
                    body.is_some(),
                    Some(owner.clone()),
                );
                if let Some(symbol) = self.symbols.last_mut() {
                    symbol.method_qualifiers = method_qualifiers;
                    symbol.arity =
                        Some((minimum_arity, (!variadic).then_some(parameter_types.len())));
                }
            }
        }

        if type_kind.is_some()
            || callable
            || matches!(
                node_kind,
                "compound_statement"
                    | "block"
                    | "statements"
                    | "enhanced_for_statement"
                    | "for_statement"
                    | "for_expression"
                    | "lambda_literal"
                    | "lambda_expression"
                    | "catch_clause"
            )
        {
            next_scope = self.scopes.len();
            self.scopes.push(Scope {
                range: node.byte_range(),
                parent: Some(scope),
                owner,
                callable: callable || self.scopes[scope].callable,
            });
        }

        if node_kind == "enhanced_for_statement"
            && let Some(name) = node.child_by_field_name("name")
        {
            self.add_symbol(
                name,
                Kind::Variable,
                next_scope,
                self.type_for(node),
                None,
                true,
                None,
            );
        }
        if !callable {
            match node_kind {
                "init_declarator" | "variable_declarator" => {
                    if let Some(name) = node
                        .child_by_field_name("name")
                        .or_else(|| node.child_by_field_name("declarator"))
                        .and_then(declarator_name)
                    {
                        let parent = node.parent().unwrap_or(node);
                        let kind = self.variable_kind(scope);
                        let mut type_name = self.type_for(parent);
                        if type_name.is_empty() {
                            type_name = self.type_for(node);
                        } else if self.language.is_c_family() {
                            type_name = cpp::declared_type(type_name, node);
                        }
                        self.add_symbol(name, kind, scope, type_name, None, true, None);
                    }
                }
                "declaration" | "field_declaration" if self.language.is_c_family() => {
                    for declarator in (0..node.named_child_count())
                        .filter(|index| {
                            node.field_name_for_named_child(*index as u32) == Some("declarator")
                        })
                        .filter_map(|index| node.named_child(index as u32))
                    {
                        if declarator.kind() != "init_declarator"
                            && let Some(name) = declarator_name(declarator)
                        {
                            let kind = self.variable_kind(scope);
                            let type_name = cpp::declared_type(self.type_for(node), declarator);
                            self.add_symbol(name, kind, scope, type_name, None, true, None);
                        }
                    }
                }
                "parameter_declaration"
                | "optional_parameter_declaration"
                | "formal_parameter"
                | "spread_parameter"
                | "parameter"
                | "class_parameter" => {
                    if let Some(name) = node
                        .child_by_field_name("declarator")
                        .and_then(declarator_name)
                        .or_else(|| name_node(node))
                    {
                        let type_name = self.type_for(node);
                        let type_name = if self.language.is_c_family()
                            && let Some(declarator) = node.child_by_field_name("declarator")
                        {
                            cpp::declared_type(type_name, declarator)
                        } else {
                            type_name
                        };
                        let is_property = node_kind == "class_parameter"
                            && node
                                .children(&mut node.walk())
                                .any(|part| matches!(self.source(part), "val" | "var"));
                        let kind = if is_property {
                            Kind::Field
                        } else {
                            Kind::Parameter
                        };
                        self.add_symbol(name, kind, scope, type_name, None, true, None);
                        if node_kind == "class_parameter"
                            && !is_property
                            && let Some(parameter) = self.symbols.last_mut()
                        {
                            parameter.local = true;
                        }
                    }
                }
                "variable_declaration" if self.language == SymbolLanguage::Kotlin => {
                    if let Some(name) = name_node(node) {
                        let kind = self.variable_kind(scope);
                        let mut type_name = self.type_for(node);
                        if type_name.is_empty()
                            && let Some(parent) = node.parent()
                        {
                            type_name = self.type_for(parent);
                        }
                        self.add_symbol(name, kind, scope, type_name, None, true, None);
                    }
                }
                "type_definition" => {
                    for declarator in node.children_by_field_name("declarator", &mut node.walk()) {
                        if let Some(name) = declarator_name(declarator) {
                            let target = cpp::declared_type(self.type_for(node), declarator);
                            self.add_symbol(name, Kind::TypeAlias, scope, target, None, true, None);
                        }
                    }
                }
                "alias_declaration" | "type_alias" | "typealias_declaration" => {
                    if let Some(name) = name_node(node) {
                        let type_name = self.type_for(node);
                        self.record_template_parameters(node, name);
                        self.add_symbol(name, Kind::TypeAlias, scope, type_name, None, true, None);
                    }
                }
                _ => {}
            }
        }

        if matches!(
            node_kind,
            "interpolated_identifier"
                | "identifier"
                | "simple_identifier"
                | "type_identifier"
                | "field_identifier"
                | "namespace_identifier"
        ) && node.named_child_count() == 0
        {
            let parent = node.parent();
            let receiver = parent.and_then(|parent| {
                if matches!(parent.kind(), "qualified_identifier" | "scoped_identifier")
                    && parent
                        .child_by_field_name("name")
                        .is_some_and(|name| name.id() == node.id())
                {
                    return parent
                        .child_by_field_name("scope")
                        .map(|receiver| normalize(self.source(receiver)));
                }

                let field = parent
                    .child_by_field_name("field")
                    .or_else(|| parent.child_by_field_name("name"));
                if field.is_some_and(|field| field.id() == node.id()) {
                    parent
                        .child_by_field_name("argument")
                        .or_else(|| parent.child_by_field_name("object"))
                        .map(|receiver| {
                            if self.language == SymbolLanguage::Cpp {
                                cpp::receiver_path(self, receiver)
                            } else if self.language.is_c_family() {
                                self.source(receiver).trim().to_owned()
                            } else {
                                self.receiver_reference(receiver)
                            }
                        })
                } else if parent.kind() == "navigation_suffix" {
                    parent
                        .parent()
                        .and_then(|navigation| named_children(navigation).next())
                        .map(|receiver| self.receiver_reference(receiver))
                } else {
                    None
                }
            });
            let call = parent
                .filter(|parent| matches!(parent.kind(), "call_expression" | "method_invocation"))
                .or_else(|| {
                    parent.and_then(|parent| parent.parent()).filter(|parent| {
                        matches!(parent.kind(), "call_expression" | "method_invocation")
                    })
                });
            let arity = call
                .and_then(|call| {
                    call.child_by_field_name("arguments").or_else(|| {
                        named_children(call)
                            .find(|child| child.kind() == "call_suffix")
                            .and_then(|suffix| {
                                named_children(suffix)
                                    .find(|child| child.kind() == "value_arguments")
                            })
                    })
                })
                .map(|arguments| arguments.named_child_count());
            self.occurrences.push(Occurrence {
                name: self.source(node).trim_matches('`').to_owned(),
                range: node.byte_range(),
                scope: next_scope,
                arrow: parent
                    .and_then(|parent| parent.child_by_field_name("operator"))
                    .is_some_and(|op| op.kind() == "->"),
                receiver,
                arity,
                declaration: None,
                type_position: node_kind == "type_identifier"
                    || parent.is_some_and(|parent| {
                        matches!(
                            parent.kind(),
                            "user_type" | "generic_type" | "scoped_type_identifier"
                        )
                    }),
            });
        }
        pending.extend(
            named_children(node)
                .rev()
                .map(|child| (child, next_scope, depth + 1)),
        );
    }

    fn receiver_reference(&self, node: Node<'_>) -> String {
        let name = match node.kind() {
            "message_expression" => node.child_by_field_name("method"),
            "member_expression" => node.child_by_field_name("property"),
            "attribute" => node.child_by_field_name("attribute"),
            "field_expression" => node.child_by_field_name("field"),
            "method_invocation" | "field_access" => node
                .child_by_field_name("name")
                .or_else(|| node.child_by_field_name("field")),
            "call_expression" => node.named_child(0).and_then(|callee| {
                if callee.kind() == "navigation_expression" {
                    callee.named_child(1)?.named_child(0)
                } else if callee.kind() == "member_expression" {
                    callee.child_by_field_name("property")
                } else if callee.kind() == "field_expression" {
                    callee.child_by_field_name("field")
                } else {
                    Some(callee)
                }
            }),
            "call" => node.child_by_field_name("function").map(|function| {
                function
                    .child_by_field_name("attribute")
                    .unwrap_or(function)
            }),
            _ => None,
        };
        name.map_or_else(
            || normalize(self.source(node)),
            |name| format!("@{}", name.start_byte()),
        )
    }

    fn variable_kind(&self, scope: usize) -> Kind {
        if self.scopes[scope].callable {
            Kind::Variable
        } else if self.type_owners.contains(&self.scopes[scope].owner) {
            Kind::Field
        } else {
            Kind::Variable
        }
    }

    fn record_template_parameters(&mut self, declaration: Node<'_>, name: Node<'_>) {
        if let Some(parameters) = declaration
            .parent()
            .filter(|parent| parent.kind() == "template_declaration")
            .and_then(|parent| parent.child_by_field_name("parameters"))
        {
            let parameters = named_children(parameters)
                .map(|parameter| {
                    let name = parameter
                        .child_by_field_name("name")
                        .or_else(|| parameter.child_by_field_name("declarator"))
                        .or_else(|| parameter.named_child(0))
                        .map_or("", |name| self.source(name));
                    let default = parameter
                        .child_by_field_name("default_type")
                        .or_else(|| parameter.child_by_field_name("default_value"))
                        .map_or("", |value| self.source(value));
                    (name.to_owned(), default.to_owned())
                })
                .collect();
            self.template_parameters
                .insert(name.start_byte(), parameters);
        }
    }

    fn type_for(&self, node: Node<'_>) -> String {
        if matches!(node.kind(), "type_alias" | "typealias_declaration") {
            return named_children(node)
                .find(|child| {
                    matches!(
                        child.kind(),
                        "user_type" | "nullable_type" | "function_type"
                    )
                })
                .map(|child| normalize(self.source(child)))
                .unwrap_or_default();
        }
        let type_node = node.child_by_field_name("type").or_else(|| {
            named_children(node).find(|child| {
                matches!(
                    child.kind(),
                    "user_type"
                        | "nullable_type"
                        | "type_identifier"
                        | "integral_type"
                        | "floating_point_type"
                        | "predefined_type"
                )
            })
        });
        if let Some(type_node) = type_node {
            let type_node = if matches!(
                type_node.kind(),
                "struct_specifier" | "class_specifier" | "union_specifier" | "enum_specifier"
            ) {
                type_node.child_by_field_name("name").unwrap_or(type_node)
            } else {
                type_node
            };
            let mut type_name = normalize(self.source(type_node));
            if self.language.is_c_family()
                && type_name != "auto"
                && named_children(node)
                    .any(|child| child.kind() == "type_qualifier" && self.source(child) == "const")
            {
                type_name.insert_str(0, "const ");
            }
            if type_name != "auto" && type_name != "var" {
                return type_name;
            }
        }
        let value = node.child_by_field_name("value").or_else(|| {
            named_children(node).find(|child| {
                matches!(
                    child.kind(),
                    "object_creation_expression"
                        | "call_expression"
                        | "integer_literal"
                        | "number_literal"
                )
            })
        });
        if let Some(value) = value {
            if value.kind() == "new_expression" {
                return value
                    .child_by_field_name("type")
                    .map(|ty| format!("{}*", self.source(ty)))
                    .unwrap_or_default();
            }
            if value.kind() == "object_creation_expression" {
                return value
                    .child_by_field_name("type")
                    .map(|node| normalize(self.source(node)))
                    .unwrap_or_default();
            }
            if value.kind() == "call_expression" {
                let function = value
                    .child_by_field_name("function")
                    .or_else(|| named_children(value).next());
                if let Some(function) = function {
                    let name = normalize(self.source(function));
                    if name.chars().next().is_some_and(char::is_uppercase) {
                        return name;
                    }
                }
            }
        }
        String::new()
    }

    fn parameter_signature(&self, parameter: Node<'_>) -> String {
        if !self.language.is_c_family() {
            return self.type_for(parameter);
        }

        let end = (0..parameter.child_count())
            .filter_map(|index| parameter.child(index))
            .find(|child| child.kind() == "=")
            .map_or(parameter.end_byte(), |separator| separator.start_byte());
        let declarator = parameter.child_by_field_name("declarator");
        let name = declarator.and_then(declarator_name);
        let by_value = declarator.is_none() || declarator == name;
        let mut omitted = Vec::new();
        let mut qualifiers = BTreeSet::new();
        for child in named_children(parameter).take_while(|child| child.start_byte() < end) {
            if child.kind() == "type_qualifier"
                && matches!(self.source(child), "const" | "volatile")
            {
                omitted.push(child.byte_range());
                if !by_value {
                    qualifiers.insert(self.source(child));
                }
            }
        }
        if let Some(name) = name {
            omitted.push(name.byte_range());
        }
        let mut outer_type = declarator;
        while let Some(inner) = outer_type.and_then(|node| node.child_by_field_name("declarator")) {
            if Some(inner) == name {
                break;
            }
            outer_type = Some(inner);
        }
        if let Some(pointer) = outer_type.filter(|node| {
            matches!(
                node.kind(),
                "pointer_declarator" | "abstract_pointer_declarator"
            )
        }) {
            omitted.extend(named_children(pointer).filter_map(|child| {
                (child.kind() == "type_qualifier"
                    && matches!(self.source(child), "const" | "volatile"))
                .then_some(child.byte_range())
            }));
        }
        let raw = &self.text[parameter.start_byte()..end];
        if raw.contains("/*") || raw.contains("//") {
            let mut nodes = vec![parameter];
            while let Some(node) = nodes.pop() {
                nodes.extend(named_children(node).filter(|child| child.start_byte() < end));
                if node.kind() == "comment" {
                    omitted.push(node.byte_range());
                }
            }
        }
        omitted.sort_by_key(|range| range.start);
        let mut signature = String::new();
        for qualifier in qualifiers {
            signature.push_str(qualifier);
            signature.push(' ');
        }
        let mut offset = parameter.start_byte();
        for range in omitted {
            signature.push_str(&self.text[offset..range.start]);
            signature.push(' ');
            offset = range.end;
        }
        signature.push_str(&self.text[offset..end]);
        let mut normalized = String::new();
        for word in signature.split_whitespace() {
            if normalized.ends_with(identifier_character) && word.starts_with(identifier_character)
            {
                normalized.push(' ');
            }
            normalized.push_str(word);
        }
        normalized
    }

    fn add_symbol(
        &mut self,
        name: Node<'_>,
        kind: Kind,
        scope: usize,
        type_name: String,
        signature: Option<String>,
        definition: bool,
        owner: Option<String>,
    ) {
        let range = name.byte_range();
        if !self.declaration_ranges.insert((range.start, range.end)) {
            return;
        }
        let owner = owner.unwrap_or_else(|| self.scopes[scope].owner.clone());
        if kind.is_type() {
            self.type_owners.insert(qualify(&owner, self.source(name)));
        }
        let mut declaration = name;
        for _ in 0..32 {
            if matches!(
                declaration.kind(),
                "class_specifier"
                    | "struct_specifier"
                    | "union_specifier"
                    | "class_declaration"
                    | "interface_declaration"
                    | "object_declaration"
                    | "record_declaration"
                    | "enum_specifier"
                    | "enum_declaration"
                    | "namespace_definition"
                    | "alias_declaration"
                    | "type_alias"
                    | "typealias_declaration"
                    | "declaration"
                    | "field_declaration"
                    | "method_declaration"
                    | "constructor_declaration"
                    | "function_definition"
                    | "function_declaration"
                    | "property_declaration"
                    | "parameter_declaration"
                    | "formal_parameter"
                    | "parameter"
                    | "preproc_def"
                    | "preproc_function_def"
            ) {
                break;
            }
            let Some(parent) = declaration.parent() else {
                break;
            };
            declaration = parent;
        }
        let declaration_text = self
            .source(declaration)
            .split('{')
            .next()
            .unwrap_or_default();
        let mut ancestor = Some(name);
        let mut anonymous_namespace = false;
        while let Some(node) = ancestor {
            if node.kind() == "namespace_definition" && node.child_by_field_name("name").is_none() {
                anonymous_namespace = true;
                break;
            }
            ancestor = node.parent();
        }
        let mut private = declaration_text
            .split_whitespace()
            .any(|word| word == "private");
        if self.language.is_c_family()
            && declaration
                .parent()
                .is_some_and(|parent| parent.kind() == "field_declaration_list")
        {
            let mut previous = declaration.prev_named_sibling();
            private = declaration
                .parent()
                .and_then(|parent| parent.parent())
                .is_some_and(|parent| parent.kind() == "class_specifier");
            while let Some(node) = previous {
                if node.kind() == "access_specifier" {
                    private = self.source(node).trim().trim_end_matches(':') != "public";
                    break;
                }
                previous = node.prev_named_sibling();
            }
        }
        self.symbols.push(Symbol {
            name: if name.kind() == "operator_name" {
                self.source(name).split_whitespace().collect()
            } else {
                self.source(name).trim_matches('`').to_owned()
            },
            kind,
            range,
            scope,
            owner,
            type_name,
            signature,
            method_qualifiers: String::new(),
            arity: None,
            definition,
            local: self.scopes[scope].callable,
            private,
            is_static: declaration_text
                .split_whitespace()
                .any(|word| word == "static"),
            file_local: kind == Kind::Macro
                || (self.language == SymbolLanguage::Kotlin
                    && private
                    && self.scopes[scope].owner.is_empty()
                    && !self.scopes[scope].callable)
                || (self.language.is_c_family()
                    && (anonymous_namespace
                        || (!matches!(kind, Kind::Field | Kind::Method)
                            && declaration_text
                                .split_whitespace()
                                .any(|word| word == "static")))),
        });
    }

    fn collect_bases(&mut self, node: Node<'_>, owner: &str, depth: usize) {
        if depth > 16 {
            return;
        }
        if matches!(
            node.kind(),
            "template_type"
                | "type_identifier"
                | "user_type"
                | "scoped_type_identifier"
                | "qualified_identifier"
        ) {
            self.bases
                .push((owner.to_owned(), normalize(self.source(node))));
            return;
        }
        for child in named_children(node) {
            self.collect_bases(child, owner, depth + 1);
        }
    }

    fn scope_distance(&self, mut scope: usize, ancestor: usize) -> Option<usize> {
        let mut distance = 0;
        loop {
            if scope == ancestor {
                return Some(distance);
            }
            scope = self.scopes.get(scope)?.parent?;
            distance += 1;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SymbolLocation {
    pub document: usize,
    pub symbol: usize,
}

pub trait IndexSource {
    fn document(&self, index: usize) -> Option<&Document>;
    fn declaration_files(&self, name: &str, prefix: bool) -> Vec<usize>;
    fn may_contain(&self, _document: usize, _name: &str) -> bool {
        true
    }
}

pub struct IndexFile<'a> {
    pub deferred: bool,
    pub path: Option<&'a str>,
    pub includes: &'a [String],
    pub language: SymbolLanguage,
    pub package: &'a str,
    pub bases: &'a [(String, String)],
}

enum IndexDocuments<'a> {
    Memory(&'a [Arc<Document>]),
    Disk(&'a dyn IndexSource),
}

impl IndexDocuments<'_> {
    fn get(&self, index: usize) -> Option<&Document> {
        match self {
            Self::Memory(documents) => documents.get(index).map(Arc::as_ref),
            Self::Disk(source) => source.document(index),
        }
    }
}

impl std::ops::Index<usize> for IndexDocuments<'_> {
    type Output = Document;

    fn index(&self, index: usize) -> &Self::Output {
        self.get(index)
            .expect("symbol locations refer to loaded documents")
    }
}

pub struct Index<'a> {
    documents: IndexDocuments<'a>,
    files: Vec<IndexFile<'a>>,
    symbols_by_name: BTreeMap<&'a str, Vec<SymbolLocation>>,
    paths: BTreeMap<&'a str, usize>,
    file_names: BTreeMap<std::ffi::OsString, Vec<usize>>,
    dependency_sets: Vec<OnceCell<BTreeSet<usize>>>,
    active_lookups: RefCell<Vec<(usize, Occurrence)>>,
    conflicting_type: Cell<bool>,
}

#[derive(Debug, Default)]
pub struct ResolutionDiagnostics {
    pub conflicting_type: bool,
    pub declarations_named: usize,
    pub receiver_type: Option<String>,
    pub rejected: BTreeMap<&'static str, usize>,
}

impl<'a> Index<'a> {
    pub fn new(documents: &'a [Arc<Document>]) -> Self {
        let mut symbols_by_name: BTreeMap<&str, Vec<SymbolLocation>> = BTreeMap::new();
        for (document, file) in documents.iter().enumerate() {
            for (symbol, declaration) in file.symbols.iter().enumerate() {
                symbols_by_name
                    .entry(&declaration.name)
                    .or_default()
                    .push(SymbolLocation { document, symbol });
            }
        }
        let files = documents
            .iter()
            .map(|document| IndexFile {
                deferred: false,
                path: document.path.as_deref(),
                language: document.language,
                includes: &document.includes,
                package: &document.package,
                bases: &document.bases,
            })
            .collect();
        Self::with_files(IndexDocuments::Memory(documents), files, symbols_by_name)
    }

    pub fn from_source(source: &'a dyn IndexSource, files: Vec<IndexFile<'a>>) -> Self {
        Self::with_files(IndexDocuments::Disk(source), files, BTreeMap::new())
    }

    fn with_files(
        documents: IndexDocuments<'a>,
        files: Vec<IndexFile<'a>>,
        symbols_by_name: BTreeMap<&'a str, Vec<SymbolLocation>>,
    ) -> Self {
        let paths: BTreeMap<_, _> = files
            .iter()
            .enumerate()
            .filter_map(|(index, document)| Some((document.path?, index)))
            .collect();
        let mut file_names = BTreeMap::<std::ffi::OsString, Vec<usize>>::new();
        for (path, document) in &paths {
            if let Some(name) = Path::new(path).file_name() {
                file_names
                    .entry(name.to_owned())
                    .or_default()
                    .push(*document);
            }
        }
        Self {
            documents,
            active_lookups: RefCell::default(),
            conflicting_type: Cell::new(false),
            symbols_by_name,
            paths,
            file_names,
            dependency_sets: (0..files.len()).map(|_| OnceCell::new()).collect(),
            files,
        }
    }

    fn symbol_locations(&self, name: &str, prefix: bool) -> Vec<SymbolLocation> {
        let matches = |candidate: &str| {
            if prefix {
                candidate.starts_with(name)
            } else {
                candidate == name
            }
        };
        match &self.documents {
            IndexDocuments::Memory(_) if prefix => self
                .symbols_by_name
                .range(name..)
                .take_while(|(candidate, _)| matches(candidate))
                .flat_map(|(_, locations)| locations.iter().copied())
                .collect(),
            IndexDocuments::Memory(_) => {
                self.symbols_by_name.get(name).cloned().unwrap_or_default()
            }
            IndexDocuments::Disk(source) => {
                let mut locations = Vec::new();
                for document in source.declaration_files(name, prefix) {
                    if let Some(file) = source.document(document) {
                        locations.extend(file.symbols.iter().enumerate().filter_map(
                            |(symbol, declaration)| {
                                matches(&declaration.name)
                                    .then_some(SymbolLocation { document, symbol })
                            },
                        ));
                    }
                }
                locations
            }
        }
    }

    pub fn resolve(&self, source: usize, occurrence: &Occurrence) -> Vec<SymbolLocation> {
        // Looking up a base, alias or return type can lead back to the same lookup.
        let mut active = self.active_lookups.borrow_mut();
        if active.len() >= 32
            || active
                .iter()
                .any(|(file, query)| *file == source && query == occurrence)
        {
            return Vec::new();
        }
        active.push((source, occurrence.clone()));
        drop(active);
        let _pop = util::defer(|| {
            self.active_lookups.borrow_mut().pop();
        });
        self.resolve_candidates(self.candidates(source, occurrence, false, None))
    }

    pub fn resolve_with_diagnostics(
        &self,
        source: usize,
        occurrence: &Occurrence,
    ) -> (Vec<SymbolLocation>, ResolutionDiagnostics) {
        self.conflicting_type.set(false);
        let mut diagnostics = ResolutionDiagnostics::default();
        let candidates = self.candidates(source, occurrence, false, Some(&mut diagnostics));
        diagnostics.conflicting_type = self.conflicting_type.get();
        (self.resolve_candidates(candidates), diagnostics)
    }

    fn resolve_candidates(
        &self,
        mut candidates: Vec<(usize, SymbolLocation)>,
    ) -> Vec<SymbolLocation> {
        candidates.sort_by_key(|(rank, location)| (*rank, *location));
        let Some((best_rank, _)) = candidates.first() else {
            return Vec::new();
        };
        let mut locations: Vec<_> = candidates
            .iter()
            .take_while(|(rank, _)| rank == best_rank)
            .map(|(_, location)| *location)
            .collect();
        if let Some(first) = locations.first().copied() {
            let symbol = &self.documents[first.document].symbols[first.symbol];
            for declaration in self.symbol_locations(&symbol.name, false) {
                if !locations.contains(&declaration)
                    && locations
                        .iter()
                        .any(|candidate| self.same_symbol(*candidate, declaration))
                {
                    locations.push(declaration);
                }
            }
        }
        locations
    }

    pub fn complete(&self, source: usize, occurrence: &Occurrence) -> Vec<SymbolLocation> {
        let mut candidates = self.candidates(source, occurrence, true, None);
        candidates.sort_by_key(|(rank, location)| (*rank, *location));
        let mut seen = BTreeSet::new();
        candidates
            .into_iter()
            .filter_map(|(_, location)| {
                let symbol = &self.documents[location.document].symbols[location.symbol];
                seen.insert((
                    self.name_in_document(source, location).to_owned(),
                    symbol.signature.as_deref(),
                    symbol.method_qualifiers.as_str(),
                ))
                .then_some(location)
            })
            .take(80)
            .collect()
    }

    pub fn name_in_document(&self, source: usize, location: SymbolLocation) -> &str {
        let document = &self.documents[location.document];
        let symbol = &document.symbols[location.symbol];
        if !symbol.local
            && let Some(import) = self.documents[source]
                .imports
                .iter()
                .find(|import| !import.wildcard && import.path == qualified(document, symbol))
        {
            return &import.alias;
        }
        &symbol.name
    }

    pub fn same_symbol(&self, left: SymbolLocation, right: SymbolLocation) -> bool {
        if left == right {
            return true;
        }
        let left_document = &self.documents[left.document];
        let right_document = &self.documents[right.document];
        let left_symbol = &left_document.symbols[left.symbol];
        let right_symbol = &right_document.symbols[right.symbol];
        if left.document != right.document && left_document.language.uses_outline() {
            return false;
        }
        left_symbol.kind != Kind::Macro
            && !left_symbol.local
            && !right_symbol.local
            && ((!left_symbol.file_local && !right_symbol.file_local)
                || left.document == right.document)
            && left_document
                .language
                .compatible_with(right_document.language)
            && left_document.package == right_document.package
            && left_symbol.owner == right_symbol.owner
            && left_symbol.name == right_symbol.name
            && (left_symbol.kind == right_symbol.kind
                || (left_symbol.kind.is_callable() && right_symbol.kind.is_callable()))
            && left_symbol.signature == right_symbol.signature
            && left_symbol.method_qualifiers == right_symbol.method_qualifiers
    }

    fn candidates(
        &self,
        source: usize,
        occurrence: &Occurrence,
        completion: bool,
        mut diagnostics: Option<&mut ResolutionDiagnostics>,
    ) -> Vec<(usize, SymbolLocation)> {
        let Some(document) = self.documents.get(source) else {
            return Vec::new();
        };
        if let Some(symbol) = occurrence.declaration {
            if let Some(diagnostics) = diagnostics {
                diagnostics.declarations_named = 1;
            }
            return vec![(
                0,
                SymbolLocation {
                    document: source,
                    symbol,
                },
            )];
        }

        let owner = &document.scopes[occurrence.scope].owner;
        let module_receiver = document
            .language
            .uses_outline()
            .then(|| {
                document.imports.iter().find(|import| {
                    import.wildcard
                        && occurrence.receiver.as_deref() == Some(import.alias.as_str())
                        && import.offset <= occurrence.range.start
                        && document
                            .scope_distance(occurrence.scope, import.scope)
                            .is_some()
                        && !document.symbols.iter().any(|symbol| {
                            symbol.local
                                && symbol.name == import.alias
                                && symbol.range.start <= occurrence.range.start
                                && document
                                    .scope_distance(occurrence.scope, symbol.scope)
                                    .is_some()
                        })
                })
            })
            .flatten();
        let mut objc_class_message = None;
        let receiver = occurrence.receiver.as_ref().and_then(|receiver| {
            if module_receiver.is_some() {
                return Some(String::new());
            }
            if document.language.is_c_family() {
                if receiver == "::" {
                    return Some(String::new());
                }
                if receiver
                    .bytes()
                    .filter(|byte| matches!(byte, b'.' | b'>' | b':'))
                    .count()
                    > 32
                {
                    return None;
                }
            }
            if document.language == SymbolLanguage::ObjectiveC
                && matches!(receiver.as_str(), "self" | "super")
            {
                let mut scope = Some(occurrence.scope);
                while let Some(index) = scope {
                    let enclosing = &document.scopes[index];
                    if enclosing.callable
                        && let Some(sign @ (b'+' | b'-')) =
                            document.text.as_bytes().get(enclosing.range.start)
                    {
                        objc_class_message = Some(*sign == b'+');
                        break;
                    }
                    scope = enclosing.parent;
                }
            }
            if receiver == "this" || receiver == "self" {
                return Some(qualify(&normalize(&document.package), owner));
            }
            if receiver == "super"
                && matches!(
                    document.language,
                    SymbolLanguage::ObjectiveC | SymbolLanguage::Java
                )
            {
                // The superclass is usually named in the imported interface, not
                // the implementation containing the message.
                let mut bases = self
                    .files
                    .iter()
                    .enumerate()
                    .filter(|(_, file)| {
                        file.language == document.language
                            && file.bases.iter().any(|(derived, _)| derived == owner)
                    })
                    .filter_map(|(index, _)| {
                        self.documents
                            .get(index)?
                            .superclasses
                            .get(owner)
                            .map(String::as_str)
                    });
                let base = bases.next()?;
                return bases.all(|other| other == base).then(|| base.to_owned());
            }
            if receiver == "super" {
                let bases: Vec<_> = document
                    .bases
                    .iter()
                    .filter(|(derived, _)| derived == owner)
                    .collect();
                if bases.len() != 1 {
                    return None;
                }
                return self.resolve_type(source, occurrence, &bases[0].1);
            }
            let (prefix, name, arrow) = if document.language.is_c_family() {
                cpp::member_path(receiver)
            } else {
                (None, receiver.as_str(), false)
            };
            let base_name = if document.language.is_c_family() {
                name.trim_end_matches("[]")
            } else {
                name
            };
            let subscripts = (name.len() - base_name.len()) / 2;
            let (base_name, call_arity) = base_name
                .rsplit_once('#')
                .and_then(|(function, count)| Some((function, count.parse::<usize>().ok()?)))
                .map_or((base_name, None), |(function, count)| {
                    (function, Some(count))
                });
            let reference = if let Some(offset) = receiver
                .strip_prefix('@')
                .and_then(|value| value.parse::<usize>().ok())
            {
                document.occurrence_at(offset)?
            } else {
                Occurrence {
                    name: base_name.to_owned(),
                    receiver: prefix.map(str::to_owned),
                    arrow,
                    arity: call_arity,
                    type_position: false,
                    ..occurrence.clone()
                }
            };
            let resolved = self.resolve(source, &reference);
            if let Some(first) = resolved.first().copied().filter(|first| {
                resolved
                    .iter()
                    .all(|other| self.same_symbol(*first, *other))
            }) {
                let symbol = &self.documents[first.document].symbols[first.symbol];
                if document.language == SymbolLanguage::ObjectiveC {
                    objc_class_message = Some(symbol.kind.is_type());
                    if symbol.type_name.trim() == "instancetype" && symbol.kind == Kind::Method {
                        if let Some(receiver) = reference.receiver.as_deref() {
                            if receiver == "self" {
                                return Some(owner.clone());
                            }
                            if let Some(ty) = self.resolve_type(source, &reference, receiver) {
                                return Some(ty);
                            }
                        }
                        return Some(symbol.owner.clone());
                    }
                }
                if call_arity.is_some() && !symbol.kind.is_callable() && !symbol.kind.is_type() {
                    return None;
                }
                if symbol.kind == Kind::TypeAlias {
                    let spelling = if call_arity.is_some() {
                        receiver.split_once('#')?.0
                    } else {
                        receiver
                    };
                    return self.resolve_type(source, &reference, spelling);
                }
                if symbol.kind.is_type() || symbol.kind == Kind::Namespace {
                    return Some(qualified(&self.documents[first.document], symbol));
                }
                let declaration = Occurrence {
                    scope: symbol.scope,
                    range: symbol.range.clone(),
                    ..reference
                };
                return self.resolve_member_type(
                    first.document,
                    &declaration,
                    &symbol.type_name,
                    (document.language == SymbolLanguage::Cpp || occurrence.arrow)
                        .then_some(occurrence.arrow),
                    subscripts,
                );
            }
            (!document.language.is_c_family() && receiver.contains("::")).then(|| receiver.clone())
        });
        if let Some(diagnostics) = diagnostics.as_deref_mut() {
            diagnostics.receiver_type = receiver.clone();
            diagnostics.declarations_named = self.symbol_locations(&occurrence.name, false).len();
        }
        if occurrence.receiver.is_some() && receiver.is_none() {
            if let Some(diagnostics) = diagnostics.as_deref_mut() {
                *diagnostics
                    .rejected
                    .entry("receiver_type_unresolved")
                    .or_default() += 1;
            }
            return Vec::new();
        }
        let mut matching = self.symbol_locations(&occurrence.name, completion);
        for import in &document.imports {
            if !import.wildcard
                && ((completion && import.alias.starts_with(&occurrence.name))
                    || (!completion && import.alias == occurrence.name))
            {
                matching.extend(self.symbol_locations(terminal(&import.path), false));
            }
        }

        matching.sort_unstable();
        matching.dedup();
        if let Some(diagnostics) = diagnostics.as_deref_mut() {
            diagnostics.declarations_named = matching.len();
        }
        let mut reject = |reason| {
            if let Some(diagnostics) = diagnostics.as_deref_mut() {
                *diagnostics.rejected.entry(reason).or_default() += 1;
            }
        };
        let mut candidates = Vec::new();
        for location in matching {
            let document_index = location.document;
            let symbol_index = location.symbol;
            let candidate_document = &self.documents[document_index];
            let symbol = &candidate_document.symbols[symbol_index];
            if !candidate_document
                .language
                .compatible_with(document.language)
            {
                reject("different_language");
                continue;
            }
            let module_member = module_receiver
                .is_some_and(|import| document.module_contains(&import.path, candidate_document));
            if module_receiver.is_some() && !module_member {
                continue;
            }
            let module_import = document.language.uses_outline() && document_index != source;
            let import_alias = document
                .imports
                .iter()
                .find(|import| {
                    if import.wildcard
                        || document
                            .scope_distance(occurrence.scope, import.scope)
                            .is_none()
                        || import.offset > occurrence.range.start
                    {
                        return false;
                    }
                    if module_import {
                        import
                            .path
                            .rsplit_once("::")
                            .is_some_and(|(module, imported)| {
                                imported == symbol.name
                                    && document.module_contains(module, candidate_document)
                            })
                    } else {
                        import.path == qualified(candidate_document, symbol)
                    }
                })
                .map(|import| import.alias.as_str());
            let cmake_include = document.language == SymbolLanguage::CMake
                && self.dependencies_of(source).contains(&document_index);
            if module_import && import_alias.is_none() && !cmake_include && !module_member {
                reject("outside_module");
                continue;
            }
            let imported_member = (document.language.is_c_family()
                || (document.language == SymbolLanguage::Java && symbol.is_static))
                && document.imports.iter().any(|import| {
                    import.path == qualified(candidate_document, symbol)
                        || (import.wildcard
                            && import.path
                                == qualify(&normalize(&candidate_document.package), &symbol.owner))
                });
            let name = import_alias.unwrap_or(&symbol.name);
            let reason = if document.language == SymbolLanguage::CMake
                && !completion
                && occurrence.arity.is_some() != symbol.kind.is_callable()
            {
                Some("cmake_command_namespace")
            } else if (completion && !name.starts_with(&occurrence.name))
                || (!completion && name != occurrence.name && symbol.name != occurrence.name)
            {
                Some("name_mismatch")
            } else if symbol.kind == Kind::Macro
                && (receiver.is_some()
                    || (document_index == source && symbol.range.start > occurrence.range.start))
            {
                Some("macro_not_visible")
            } else if occurrence.type_position
                && !symbol.kind.is_type()
                && symbol.kind != Kind::Macro
            {
                Some("not_a_type")
            } else if matches!(symbol.method_qualifiers.as_str(), "+" | "-")
                && objc_class_message
                    .is_some_and(|class| class != (symbol.method_qualifiers == "+"))
            {
                Some("objc_method_kind_mismatch")
            } else if occurrence.arity.zip(symbol.arity).is_some_and(
                |(arity, (minimum, maximum))| {
                    arity < minimum || maximum.is_some_and(|maximum| arity > maximum)
                },
            ) {
                Some("argument_count_mismatch")
            } else if document.language.is_c_family()
                && symbol.kind == Kind::Variable
                && !symbol.local
                && document_index != source
                && document.path.is_some()
                && candidate_document.path.is_some()
                && !self.dependencies_of(source).contains(&document_index)
            {
                Some("variable_outside_dependencies")
            } else if symbol.file_local
                && document_index != source
                && !self.dependencies_of(source).contains(&document_index)
            {
                Some("file_local_outside_dependencies")
            } else if symbol.private
                && (symbol.owner != *owner || document.package != candidate_document.package)
            {
                Some("private_outside_owner")
            } else {
                None
            };
            if let Some(reason) = reason {
                reject(reason);
                continue;
            }
            if document.language == SymbolLanguage::Kotlin
                && symbol.kind == Kind::Function
                && candidate_document.package != document.package
                && !document.imports.iter().any(|import| {
                    import.path == qualified(candidate_document, symbol)
                        || (import.wildcard
                            && import.path == normalize(&candidate_document.package))
                })
            {
                reject("extension_not_imported");
                continue;
            }
            // Unscoped enumerators are also visible in the enum's enclosing scope.
            let injected_owner = (symbol.kind == Kind::UnscopedEnumMember)
                .then(|| candidate_document.scopes[symbol.scope].parent)
                .flatten()
                .map(|scope| candidate_document.scopes[scope].owner.as_str());
            let rank = if symbol.local {
                if document_index != source || symbol.range.start > occurrence.range.start {
                    reject("local_outside_file_or_before_declaration");
                    continue;
                }
                let Some(distance) = document.scope_distance(occurrence.scope, symbol.scope) else {
                    reject("outside_lexical_scope");
                    continue;
                };
                if receiver.is_some() {
                    reject("local_is_not_member");
                    continue;
                }
                distance
            } else if let Some(receiver) = &receiver {
                if injected_owner != Some(receiver.as_str())
                    && (receiver.is_empty() && !symbol.owner.is_empty()
                        || !receiver.is_empty()
                            && !self.owner_matches(source, receiver, document_index, &symbol.owner))
                {
                    reject("receiver_owner_mismatch");
                    continue;
                }
                if qualify(&normalize(&candidate_document.package), &symbol.owner) == *receiver {
                    100
                } else {
                    110
                }
            } else if !symbol.owner.is_empty()
                && !injected_owner.is_some_and(|enclosing| {
                    enclosing.is_empty()
                        || owner == enclosing
                        || owner
                            .strip_prefix(enclosing)
                            .is_some_and(|tail| tail.starts_with("::"))
                })
                && !imported_member
                && !self.owner_matches(
                    source,
                    &qualify(&normalize(&document.package), owner),
                    document_index,
                    &symbol.owner,
                )
                && !owner.starts_with(&format!("{}::", symbol.owner))
            {
                reject("not_in_visible_owner");
                continue;
            } else if !symbol.owner.is_empty() {
                100
            } else if document_index == source {
                200
            } else if document.language.is_c_family()
                && self.dependencies_of(source).contains(&document_index)
            {
                250
            } else if module_import && (import_alias.is_some() || cmake_include) {
                250
            } else if document.package == candidate_document.package
                || document.imports.iter().any(|import| {
                    import.path == qualified(candidate_document, symbol)
                        || (import.wildcard
                            && import.path == normalize(&candidate_document.package))
                })
            {
                300
            } else {
                reject("not_imported");
                continue;
            };
            candidates.push((
                rank,
                SymbolLocation {
                    document: document_index,
                    symbol: symbol_index,
                },
            ));
        }
        candidates
    }

    fn resolve_type(
        &self,
        source: usize,
        occurrence: &Occurrence,
        type_name: &str,
    ) -> Option<String> {
        self.resolve_member_type(source, occurrence, type_name, None, 0)
    }

    // Bind an unqualified type argument before switching from the use site to
    // an alias or operator declaration in another namespace.
    fn qualify_template_argument(
        &self,
        source: usize,
        occurrence: &Occurrence,
        argument: &str,
    ) -> String {
        let (ty, _) = cpp::unqualified(argument.trim_end_matches(['*', '&', ' ']));
        if ty.is_empty() || !ty.chars().all(identifier_character) {
            return argument.to_owned();
        }
        let reference = Occurrence {
            name: ty.to_owned(),
            type_position: true,
            receiver: None,
            arity: None,
            declaration: None,
            ..occurrence.clone()
        };
        let resolved = self.resolve(source, &reference);
        if let Some(&first) = resolved.first()
            && resolved.iter().all(|&other| self.same_symbol(first, other))
        {
            let document = &self.documents[first.document];
            let absolute = format!("::{}", qualified(document, &document.symbols[first.symbol]));
            // Preserve qualifiers and pointer/reference declarators on the actual argument.
            let offset = ty.as_ptr().addr() - argument.as_ptr().addr();
            let mut spelling = argument.to_owned();
            spelling.replace_range(offset..offset + ty.len(), &absolute);
            return spelling;
        }
        argument.to_owned()
    }

    fn resolve_member_type(
        &self,
        mut source: usize,
        occurrence: &Occurrence,
        type_name: &str,
        mut arrow: Option<bool>,
        mut subscripts: usize,
    ) -> Option<String> {
        let mut spelling = normalize(type_name);
        let mut occurrence = occurrence.clone();
        occurrence.receiver = None;
        occurrence.declaration = None;
        let mut const_object = false;
        for _ in 0..24 {
            let text = spelling.trim_end_matches(['&', '?', ' ']);
            let (text, is_const) = cpp::unqualified(text);
            const_object |= is_const;
            let mut text = text;
            while subscripts > 0 {
                let Some(element) = text.strip_suffix("[]").or_else(|| text.strip_suffix('*'))
                else {
                    break;
                };
                subscripts -= 1;
                text = element.trim_end();
            }
            let text = if let Some(pointee) = text.strip_suffix('*') {
                if arrow == Some(false) || pointee.trim_end().ends_with('*') {
                    return None;
                }
                arrow = arrow.map(|_| false);
                pointee.trim_end()
            } else {
                text
            };
            let (base, args) = cpp::template_parts(text);
            let mut reference = Occurrence {
                name: terminal(base).to_owned(),
                type_position: true,
                arity: None,
                ..occurrence.clone()
            };
            if self.documents[source].language.is_c_family()
                && let Some((owner, name)) = base.rsplit_once("::")
            {
                reference.name = name.to_owned();
                reference.receiver = Some(if owner.is_empty() { "::" } else { owner }.to_owned());
            }
            let mut resolved =
                if !self.documents[source].language.is_c_family() && base.contains("::") {
                    self.symbol_locations(&reference.name, false)
                        .into_iter()
                        .filter(|location| {
                            let file = &self.documents[location.document];
                            let symbol = &file.symbols[location.symbol];
                            file.language
                                .compatible_with(self.documents[source].language)
                                && symbol.kind.is_type()
                                && qualified(file, symbol) == base
                        })
                        .collect()
                } else {
                    self.resolve(source, &reference)
                };
            if let Some(arguments) = args {
                let mut specialization = reference.clone();
                specialization.name = format!("{}<{arguments}>", reference.name);
                let specialized = self.resolve(source, &specialization);
                if !specialized.is_empty() {
                    resolved = specialized;
                }
            }
            let first = resolved.first().copied()?;
            let document = &self.documents[first.document];
            let symbol = &document.symbols[first.symbol];
            if resolved.iter().any(|other| {
                !self.same_symbol(first, *other)
                    || (symbol.kind == Kind::TypeAlias
                        && self.documents[other.document].symbols[other.symbol].type_name
                            != symbol.type_name)
            }) {
                if symbol.kind == Kind::TypeAlias {
                    self.conflicting_type.set(true);
                }
                return None;
            }
            let parameters = document.template_parameters.get(&symbol.range.start);
            let mut bound_arguments: Vec<_> = args
                .into_iter()
                .filter(|args| !args.is_empty())
                .flat_map(cpp::arguments)
                .map(|argument| self.qualify_template_argument(source, &occurrence, argument))
                .collect();
            if let Some(parameters) = parameters {
                cpp::bind_defaults(parameters, &mut bound_arguments)?;
            }
            let substitute = |value: &str| {
                cpp::substitute(
                    value,
                    parameters.map(Vec::as_slice).unwrap_or_default(),
                    &bound_arguments,
                )
            };
            if symbol.kind == Kind::TypeAlias {
                spelling = substitute(&symbol.type_name)?;
                source = first.document;
                occurrence.scope = symbol.scope;
                occurrence.range = symbol.range.clone();
                continue;
            }
            let owner = qualified(document, symbol);
            if subscripts == 0 && arrow != Some(true) {
                return Some(owner);
            }
            // The class declaration contains its operator declarations, including
            // methods with out-of-line definitions. Avoid loading unrelated files
            // containing the same operator from the project archive.
            let operator = if subscripts > 0 {
                "operator[]"
            } else {
                "operator->"
            };
            let mut operators = resolved
                .iter()
                .flat_map(|class| {
                    self.documents[class.document]
                        .symbols
                        .iter()
                        .enumerate()
                        .filter(|(_, candidate)| {
                            candidate.name == operator && candidate.owner == owner
                        })
                        .map(|(symbol, _)| SymbolLocation {
                            document: class.document,
                            symbol,
                        })
                })
                .collect::<Vec<_>>();
            if operators.is_empty() {
                let mut bases = resolved
                    .iter()
                    .flat_map(|location| self.documents[location.document].bases.iter())
                    .filter(|(derived, _)| *derived == owner)
                    .map(|(_, base)| base)
                    .collect::<BTreeSet<_>>();
                if bases.len() != 1 {
                    return None;
                }
                spelling = substitute(bases.pop_first()?)?;
                source = first.document;
                occurrence.scope = symbol.scope;
                continue;
            }
            if const_object
                || operators.iter().any(|loc| {
                    !self.documents[loc.document].symbols[loc.symbol]
                        .method_qualifiers
                        .contains("const")
                })
            {
                operators.retain(|loc| {
                    self.documents[loc.document].symbols[loc.symbol]
                        .method_qualifiers
                        .contains("const")
                        == const_object
                });
            }
            let method = *operators.first()?;
            let method_symbol = &self.documents[method.document].symbols[method.symbol];
            if operators.iter().any(|loc| {
                self.documents[loc.document].symbols[loc.symbol].type_name
                    != method_symbol.type_name
            }) {
                return None;
            }
            subscripts = subscripts.saturating_sub(1);
            spelling = substitute(&method_symbol.type_name)?;
            source = method.document;
            occurrence.scope = method_symbol.scope;
            occurrence.range = method_symbol.range.clone();
            const_object = false;
        }
        None
    }

    fn append_dependencies(&self, source: usize, pending: &mut Vec<usize>) {
        let document = &self.files[source];
        let Some(path) = document.path else {
            return;
        };
        let includes = if document.deferred {
            let Some(doc) = self.documents.get(source) else {
                return;
            };
            &doc.includes[..]
        } else {
            document.includes
        };
        let path = Path::new(path);
        for include in includes {
            let relative_path =
                normalize_path(&path.parent().unwrap_or_else(|| Path::new("")).join(include));
            if let Some(target) = self
                .paths
                .get(relative_path.to_str().unwrap_or_default())
                .copied()
            {
                pending.push(target);
                continue;
            }
            if document.language == SymbolLanguage::CMake {
                continue;
            }
            let candidates = Path::new(include)
                .file_name()
                .and_then(|name| self.file_names.get(name));
            for target in candidates.into_iter().flatten() {
                let Some(candidate) = self.files[*target].path else {
                    continue;
                };
                let candidate = Path::new(candidate);
                if path.components().next() == candidate.components().next()
                    && candidate.ends_with(include)
                {
                    pending.push(*target);
                }
            }
        }
    }

    fn dependencies_of(&self, source: usize) -> &BTreeSet<usize> {
        self.dependency_sets[source].get_or_init(|| {
            let mut dependencies = BTreeSet::new();
            let mut pending = Vec::new();
            self.append_dependencies(source, &mut pending);
            while let Some(document) = pending.pop() {
                if document != source && dependencies.insert(document) {
                    self.append_dependencies(document, &mut pending);
                }
            }
            dependencies
        })
    }

    fn owner_matches(&self, source: usize, receiver: &str, candidate: usize, owner: &str) -> bool {
        if owner.is_empty() {
            return false;
        }
        let qualified_owner = qualify(&normalize(&self.documents[candidate].package), owner);
        if qualified_owner == receiver {
            return true;
        }
        let mut pending = vec![receiver.to_owned()];
        let mut seen = BTreeSet::new();
        while let Some(receiver) = pending.pop() {
            if seen.len() >= 32 || !seen.insert(receiver.clone()) {
                continue;
            }
            for (document_index, document) in self.files.iter().enumerate() {
                if !document
                    .language
                    .compatible_with(self.documents[source].language)
                {
                    continue;
                }
                let (package, bases) = if document.deferred {
                    if let IndexDocuments::Disk(provider) = &self.documents
                        && !provider.may_contain(document_index, terminal(&receiver))
                    {
                        continue;
                    }
                    let Some(doc) = self.documents.get(document_index) else {
                        continue;
                    };
                    (doc.package.as_str(), doc.bases.as_slice())
                } else {
                    (document.package, document.bases)
                };
                for edge @ (derived, base) in bases {
                    if qualify(&normalize(package), derived) != receiver
                        || self.documents.get(document_index).is_none()
                    {
                        continue;
                    }
                    let occurrence = Occurrence {
                        name: base.clone(),
                        range: 0..0,
                        arrow: false,
                        scope: 0,
                        receiver: None,
                        arity: None,
                        declaration: None,
                        type_position: true,
                    };
                    if self.documents[document_index]
                        .objc_protocol_edges
                        .contains(edge)
                        && !self.symbol_locations(base, false).iter().any(|location| {
                            let target = &self.documents[location.document];
                            target.language == SymbolLanguage::ObjectiveC
                                && target.symbols[location.symbol].kind == Kind::Interface
                        })
                    {
                        continue;
                    }
                    if let Some(base) = self.resolve_type(document_index, &occurrence, base) {
                        if base == qualified_owner {
                            return true;
                        }
                        pending.push(base);
                    }
                }
            }
        }
        false
    }
}

fn named_children(node: Node<'_>) -> impl DoubleEndedIterator<Item = Node<'_>> {
    (0..node.named_child_count()).filter_map(move |index| node.named_child(index as u32))
}

fn name_node(node: Node<'_>) -> Option<Node<'_>> {
    node.child_by_field_name("name")
        .and_then(declarator_name)
        .or_else(|| {
            named_children(node).find(|child| {
                matches!(
                    child.kind(),
                    "identifier" | "type_identifier" | "simple_identifier"
                )
            })
        })
}

fn declarator_name(node: Node<'_>) -> Option<Node<'_>> {
    let mut node = node;
    for _ in 0..32 {
        if matches!(
            node.kind(),
            "identifier"
                | "type_identifier"
                | "field_identifier"
                | "simple_identifier"
                | "namespace_identifier"
                | "operator_name"
        ) {
            return Some(node);
        }
        node = node
            .child_by_field_name("declarator")
            .or_else(|| node.child_by_field_name("name"))
            .or_else(|| {
                matches!(
                    node.kind(),
                    "reference_declarator" | "parenthesized_declarator"
                )
                .then(|| node.named_child(0))
                .flatten()
            })?;
    }
    None
}

fn find_declarator<'tree>(node: Node<'tree>, kind: &str) -> Option<Node<'tree>> {
    let mut node = node;
    for _ in 0..32 {
        if node.kind() == kind {
            return Some(node);
        }
        node = node.child_by_field_name("declarator").or_else(|| {
            (node.kind() == "reference_declarator")
                .then(|| node.named_child(0))
                .flatten()
        })?;
    }
    None
}

fn identifier_character(character: char) -> bool {
    character.is_alphanumeric() || character == '_' || character == '$'
}

fn normalize(text: &str) -> String {
    text.trim()
        .replace('.', "::")
        .trim_end_matches('?')
        .to_owned()
}

fn terminal(text: &str) -> &str {
    text.rsplit("::").next().unwrap_or(text)
}

fn qualify(owner: &str, name: &str) -> String {
    if owner.is_empty() {
        name.to_owned()
    } else {
        format!("{owner}::{name}")
    }
}

fn qualified(document: &Document, symbol: &Symbol) -> String {
    let owner = if document.language == SymbolLanguage::Kotlin && symbol.kind == Kind::Function {
        ""
    } else {
        &symbol.owner
    };
    qualify(&normalize(&document.package), &qualify(owner, &symbol.name))
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            component => normalized.push(component.as_os_str()),
        }
    }
    normalized
}
