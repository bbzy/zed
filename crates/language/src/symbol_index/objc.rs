use super::{Document, Kind, Node, Occurrence, Scope, named_children};

/// Some extensions register Objective-C for all .h files. Recover native C++
/// declarations in those buffers without changing the editor's language mode.
pub(super) fn cpp_tree(root: Node<'_>, text: &str) -> Option<tree_sitter::Tree> {
    if !["namespace", "::", "class", "template"]
        .iter()
        .any(|token| text.contains(token))
    {
        return None;
    }
    let mut pending = vec![root];
    while let Some(node) = pending.pop() {
        if matches!(
            node.kind(),
            "class_interface"
                | "class_implementation"
                | "protocol_declaration"
                | "class_declaration"
                | "message_expression"
                | "protocol_forward_declaration"
                | "module_import"
        ) {
            return None;
        }
        pending.extend(named_children(node));
    }
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&tree_sitter_cpp::LANGUAGE.into())
        .ok()?;
    parser.parse(text, None)
}

impl Document {
    pub(super) fn visit_objc<'tree>(
        &mut self,
        node: Node<'tree>,
        scope: usize,
        depth: usize,
        pending: &mut Vec<(Node<'tree>, usize, usize)>,
    ) -> bool {
        let mut inner = scope;
        match node.kind() {
            "class_interface" | "class_implementation" | "protocol_declaration" => {
                let Some(name) = named_children(node).find(|n| n.kind() == "identifier") else {
                    return false;
                };
                let owner = self.source(name).to_owned();
                let protocol = node.kind() == "protocol_declaration";
                if node.child_by_field_name("category").is_none() {
                    self.add_symbol(
                        name,
                        if protocol {
                            Kind::Interface
                        } else {
                            Kind::Class
                        },
                        scope,
                        String::new(),
                        None,
                        node.kind() != "class_interface",
                        None,
                    );
                }
                if let Some(base) = node.child_by_field_name("superclass") {
                    self.superclasses
                        .insert(owner.clone(), self.source(base).to_owned());
                    self.bases
                        .push((owner.clone(), self.source(base).to_owned()));
                }
                for list in named_children(node).filter(|child| {
                    matches!(
                        child.kind(),
                        "parameterized_arguments" | "protocol_reference_list"
                    )
                }) {
                    for argument in named_children(list) {
                        let protocol = self.source(argument);
                        if protocol.chars().all(|c| c.is_alphanumeric() || c == '_') {
                            let edge = (owner.clone(), protocol.to_owned());
                            self.objc_protocol_edges.insert(edge.clone());
                            self.bases.push(edge);
                        }
                    }
                }
                inner = self.scopes.len();
                self.scopes.push(Scope {
                    range: node.byte_range(),
                    parent: Some(scope),
                    owner,
                    callable: false,
                });
            }
            "class_declaration" | "protocol_forward_declaration" => {
                for name in named_children(node).filter(|n| n.kind() == "identifier") {
                    self.add_symbol(
                        name,
                        if node.kind() == "class_declaration" {
                            Kind::Class
                        } else {
                            Kind::Interface
                        },
                        scope,
                        String::new(),
                        None,
                        false,
                        None,
                    );
                }
            }
            "method_definition" | "method_declaration" | "message_expression" => {
                let message = node.kind() == "message_expression";
                let pieces: Vec<_> = if message {
                    node.children_by_field_name("method", &mut node.walk())
                        .collect()
                } else {
                    named_children(node)
                        .filter(|n| n.kind() == "identifier")
                        .collect()
                };
                let Some(&first) = pieces.first() else {
                    return false;
                };
                let mut selector = String::new();
                let mut arity = 0;
                for piece in &pieces {
                    selector.push_str(self.source(*piece));
                    let mut next = piece.next_sibling();
                    while next.is_some_and(|n| n.is_extra()) {
                        next = next.and_then(|n| n.next_sibling());
                    }
                    if next.is_some_and(|n| matches!(n.kind(), ":" | "method_parameter")) {
                        selector.push(':');
                        arity += 1;
                    }
                }
                let receiver = node
                    .child_by_field_name("receiver")
                    .map(|n| self.receiver_reference(n));
                let mut declaration = None;
                if !message {
                    let ty = named_children(node)
                        .find(|n| n.kind() == "method_type")
                        .and_then(|n| n.named_child(0))
                        .map(|n| self.source(n).to_owned())
                        .unwrap_or_default();
                    let id = self.symbols.len();
                    let sign = node
                        .child(0)
                        .map(|n| self.source(n).to_owned())
                        .unwrap_or_default();
                    self.add_symbol(
                        first,
                        Kind::Method,
                        scope,
                        ty,
                        None,
                        node.kind() == "method_definition",
                        None,
                    );
                    if let Some(symbol) = self.symbols.get_mut(id) {
                        symbol.name = selector.clone();
                        symbol.method_qualifiers = sign;
                        symbol.arity = Some((arity, Some(arity)));
                        declaration = Some(id);
                    }
                    inner = self.scopes.len();
                    self.scopes.push(Scope {
                        range: node.byte_range(),
                        parent: Some(scope),
                        owner: self.scopes[scope].owner.clone(),
                        callable: true,
                    });
                }
                for piece in &pieces {
                    if message || *piece != first {
                        self.occurrences.push(Occurrence {
                            name: selector.clone(),
                            range: piece.byte_range(),
                            scope: inner,
                            receiver: receiver.clone(),
                            arrow: false,
                            arity: Some(arity),
                            declaration,
                            type_position: false,
                        });
                    }
                }
                pending.extend(
                    named_children(node)
                        .rev()
                        .filter(|child| !pieces.contains(child))
                        .map(|child| (child, inner, depth + 1)),
                );
                return true;
            }
            "method_parameter" => {
                if let Some(name) = node
                    .child_by_field_name("declarator")
                    .or_else(|| named_children(node).find(|n| n.kind() == "identifier"))
                {
                    let ty = named_children(node)
                        .find(|n| n.kind() == "method_type")
                        .and_then(|n| n.named_child(0))
                        .map(|n| self.source(n).to_owned())
                        .unwrap_or_default();
                    self.add_symbol(name, Kind::Parameter, scope, ty, None, true, None);
                }
            }
            "struct_declaration" => {
                let ty = named_children(node)
                    .next()
                    .map(|n| self.source(n).to_owned())
                    .unwrap_or_default();
                for decl in named_children(node).filter(|n| n.kind() == "struct_declarator") {
                    if let Some(name) = decl.named_child(0).and_then(super::declarator_name) {
                        self.add_symbol(name, Kind::Field, scope, ty.clone(), None, true, None);
                    }
                }
            }
            _ => return false,
        }
        pending.extend(
            named_children(node)
                .rev()
                .map(|child| (child, inner, depth + 1)),
        );
        true
    }
}
