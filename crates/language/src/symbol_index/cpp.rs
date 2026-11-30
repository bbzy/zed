use super::{Document, Node, declarator_name, named_children};

pub(super) fn declared_type(mut name: String, mut declarator: Node<'_>) -> String {
    loop {
        match declarator.kind() {
            "pointer_declarator" => name.push('*'),
            "array_declarator" => name.push_str("[]"),
            _ => {}
        }
        let Some(inner) = declarator.child_by_field_name("declarator").or_else(|| {
            matches!(
                declarator.kind(),
                "reference_declarator" | "parenthesized_declarator"
            )
            .then(|| declarator.named_child(0))
            .flatten()
        }) else {
            return name;
        };
        declarator = inner;
    }
}

pub(super) fn return_type(
    document: &Document,
    node: Node<'_>,
    function: Option<Node<'_>>,
) -> String {
    if let Some(trailing) = function
        .and_then(|function| named_children(function).find(|n| n.kind() == "trailing_return_type"))
        .and_then(|n| n.named_child(0))
    {
        return document.source(trailing).to_owned();
    }
    let name = document.type_for(node);
    match node.child_by_field_name("declarator") {
        Some(declarator) => declared_type(name, declarator),
        None => name,
    }
}

// Keep the receiver path independent of identifiers and operators inside an index.
pub(super) fn receiver_path(document: &Document, mut node: Node<'_>) -> String {
    let mut suffixes: Vec<std::borrow::Cow<str>> = Vec::new();
    while suffixes.len() < 32 {
        match node.kind() {
            "parenthesized_expression" if node.named_child_count() == 1 => {
                node = node.named_child(0).unwrap();
            }
            "call_expression" => {
                let (Some(function), Some(args)) = (
                    node.child_by_field_name("function"),
                    node.child_by_field_name("arguments"),
                ) else {
                    break;
                };
                let arity = named_children(args)
                    .filter(|child| child.kind() != "comment")
                    .count();
                suffixes.push(format!("#{arity}").into());
                node = function;
            }
            "subscript_expression" => {
                let Some(base) = node.child_by_field_name("argument") else {
                    break;
                };
                suffixes.push("[]".into());
                node = base;
            }
            "field_expression" => {
                let (Some(base), Some(field), Some(operator)) = (
                    node.child_by_field_name("argument"),
                    node.child_by_field_name("field"),
                    node.child_by_field_name("operator"),
                ) else {
                    break;
                };
                suffixes.push(document.source(field).into());
                suffixes.push(document.source(operator).into());
                node = base;
            }
            _ => break,
        }
    }
    let mut path = document.source(node).trim().to_owned();
    for suffix in suffixes.into_iter().rev() {
        path.push_str(&suffix);
    }
    path
}

pub(super) fn member_path(path: &str) -> (Option<&str>, &str, bool) {
    if let Some((i, op)) = [".", "->", "::"]
        .into_iter()
        .filter_map(|op| path.rfind(op).map(|i| (i, op)))
        .max_by_key(|(i, _)| *i)
    {
        let parent = path[..i].trim();
        (
            Some(if parent.is_empty() { "::" } else { parent }),
            path[i + op.len()..].trim(),
            op == "->",
        )
    } else {
        (None, path, false)
    }
}

pub(super) fn unqualified(text: &str) -> (&str, bool) {
    let mut text = text.trim();
    let mut is_const = false;
    loop {
        let trim_qualifier = |keyword| {
            text.strip_prefix(keyword)
                .filter(|rest| rest.starts_with(char::is_whitespace))
                .or_else(|| {
                    text.strip_suffix(keyword)
                        .filter(|rest| rest.ends_with(char::is_whitespace))
                })
        };
        if let Some(rest) = trim_qualifier("const") {
            is_const = true;
            text = rest.trim();
        } else if let Some(rest) = trim_qualifier("volatile") {
            text = rest.trim();
        } else {
            return (text, is_const);
        }
    }
}

pub(super) fn template_parts(text: &str) -> (&str, Option<&str>) {
    text.split_once('<')
        .and_then(|(name, args)| Some((name.trim(), Some(args.strip_suffix('>')?))))
        .unwrap_or((text, None))
}

pub(super) fn arguments(text: &str) -> impl Iterator<Item = &str> {
    let mut quote = None;
    let mut escaped = false;
    let mut depth = 0usize;
    text.split(move |c| {
        if let Some(end) = quote {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == end {
                quote = None;
            }
        } else {
            match c {
                '\'' | '"' => quote = Some(c),
                '<' | '(' | '[' | '{' => depth += 1,
                '>' | ')' | ']' | '}' => depth = depth.saturating_sub(1),
                ',' if depth == 0 => return true,
                _ => {}
            }
        }
        false
    })
    .map(str::trim)
}

pub(super) fn bind_defaults(parameters: &[(String, String)], args: &mut Vec<String>) -> Option<()> {
    for (index, (_, default)) in parameters.iter().enumerate().skip(args.len()) {
        let bound = substitute(default, &parameters[..index], args)?;
        args.push(bound);
    }
    Some(())
}

pub(super) fn substitute(
    text: &str,
    parameters: &[(String, String)],
    args: &[String],
) -> Option<String> {
    if parameters.is_empty() {
        return Some(text.to_owned());
    }

    let mut result = String::new();
    let mut remaining = text;
    while let Some(first) = remaining.chars().next() {
        if super::identifier_character(first) {
            let end = remaining
                .find(|c| !super::identifier_character(c))
                .unwrap_or(remaining.len());
            let token = &remaining[..end];
            if let Some((index, _)) = parameters
                .iter()
                .enumerate()
                .find(|(_, (name, _))| name == token)
            {
                let value = args.get(index)?;
                if value.is_empty() || result.len().saturating_add(value.len()) > 65536 {
                    return None;
                }
                result.push_str(value);
            } else {
                result.push_str(token);
            }
            remaining = &remaining[end..];
        } else {
            result.push(first);
            remaining = &remaining[first.len_utf8()..];
        }
    }
    Some(result)
}

// Export and inline annotations can make the grammar interpret a class as a
// function or a return type as an ERROR. Mask only the misplaced annotation,
// retaining byte offsets into the original buffer.
pub(super) fn recover_annotations(root: Node<'_>, text: &str) -> Option<tree_sitter::Tree> {
    let mut masked = None;
    let mut pending = vec![root];
    while let Some(node) = pending.pop() {
        if node.kind() != "compound_statement" || node.has_error() {
            pending.extend(named_children(node));
        }
        if node.kind() != "function_definition" && node.kind() != "field_declaration" {
            continue;
        }
        let Some(ty) = node.child_by_field_name("type") else {
            continue;
        };
        let Some(decl) = node.child_by_field_name("declarator") else {
            continue;
        };
        let annotation = match ty.kind() {
            "class_specifier" | "struct_specifier"
                if decl.kind() == "identifier" && ty.child_by_field_name("body").is_none() =>
            {
                ty.child_by_field_name("name")
            }
            "type_identifier"
                if declarator_name(decl).is_some_and(|name| name.kind() == "operator_name")
                    && named_children(node)
                        .any(|child| child.is_error() && child.end_byte() <= decl.start_byte()) =>
            {
                Some(ty)
            }
            _ => None,
        };
        if let Some(annotation) = annotation {
            let name = text.get(annotation.byte_range())?;
            if name.bytes().any(|b| b.is_ascii_uppercase())
                && name
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
            {
                masked.get_or_insert_with(|| text.as_bytes().to_vec())[annotation.byte_range()]
                    .fill(b' ');
            }
        }
    }
    let masked = masked?;
    let mut parser = tree_sitter::Parser::new();
    parser.set_language(&root.language()).ok()?;
    parser.parse(masked, None)
}
