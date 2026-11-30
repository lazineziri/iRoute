use std::time::Instant;

use serde::Serialize;
use tree_sitter::{Node, ParseOptions, ParseState, Parser};

use crate::execution::RunError;

const MAX_IMPORT_NODES: usize = 4096;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Language {
    Rust,
    TypeScript,
    Tsx,
}

impl Language {
    pub fn name(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::TypeScript => "typescript",
            Self::Tsx => "typescriptreact",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(super) struct SourceRange {
    pub start_line: usize,
    pub start_column: usize,
    pub end_line: usize,
    pub end_column: usize,
    #[serde(skip)]
    pub start_byte: usize,
    #[serde(skip)]
    pub end_byte: usize,
}

impl SourceRange {
    pub fn from_node(node: Node<'_>) -> Self {
        let start = node.start_position();
        let end = node.end_position();
        Self {
            start_line: start.row + 1,
            start_column: start.column + 1,
            end_line: end.row + 1,
            end_column: end.column + 1,
            start_byte: node.start_byte(),
            end_byte: node.end_byte(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Relation {
    Imports,
    Calls,
    References,
    Implements,
    Extends,
    Instantiates,
    Tests,
    Configuration,
}

impl Relation {
    pub fn label(self) -> &'static str {
        match self {
            Self::Imports => "imports",
            Self::Calls => "calls",
            Self::References => "references",
            Self::Implements => "implements",
            Self::Extends => "extends",
            Self::Instantiates => "instantiates",
            Self::Tests => "tests",
            Self::Configuration => "configuration",
        }
    }
}

#[derive(Debug)]
pub(super) struct Declaration {
    pub name: String,
    pub kind: &'static str,
    pub at: SourceRange,
    pub extent: SourceRange,
    pub default_export: bool,
}

pub(super) enum Target {
    Name(String),
    Import {
        path: String,
        member: Option<String>,
        binding: Option<String>,
    },
    Unknown(&'static str),
}

pub(super) struct Fact {
    pub owner: Option<usize>,
    pub relation: Relation,
    pub target: Target,
    pub at: SourceRange,
}

pub(super) struct Parsed {
    pub declarations: Vec<Declaration>,
    pub facts: Vec<Fact>,
    pub line_count: usize,
    pub syntax_errors: bool,
}

pub(super) fn parse(
    language: Language,
    text: &str,
    deadline: Instant,
    budget: &mut usize,
) -> Result<Parsed, RunError> {
    let language_impl = match language {
        Language::Rust => tree_sitter_rust::LANGUAGE,
        Language::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT,
        Language::Tsx => tree_sitter_typescript::LANGUAGE_TSX,
    };
    let mut parser = Parser::new();
    parser
        .set_language(&language_impl.into())
        .map_err(|_| RunError::io("Could not initialize the dependency syntax parser."))?;
    let mut expired = |_: &ParseState| Instant::now() >= deadline;
    let tree = parser
        .parse_with_options(
            &mut |offset, _| text.as_bytes().get(offset..).unwrap_or_default(),
            None,
            Some(ParseOptions::new().progress_callback(&mut expired)),
        )
        .ok_or_else(syntax_budget)?;
    let root = tree.root_node();
    let mut parsed = Parsed {
        declarations: Vec::new(),
        facts: Vec::new(),
        line_count: root.end_position().row + 1,
        syntax_errors: root.has_error(),
    };
    let mut pending = vec![(root, None)];
    while let Some((node, mut owner)) = pending.pop() {
        *budget = budget.checked_sub(1).ok_or_else(syntax_budget)?;
        if Instant::now() >= deadline {
            return Err(syntax_budget());
        }
        if let Some(next) = node.next_named_sibling() {
            pending.push((next, owner));
        }
        if let Some(decl) = declaration(node, text) {
            owner = Some(parsed.declarations.len());
            parsed.declarations.push(decl);
        }
        let previous = parsed.facts.len();
        let descend = collect(node, text, owner, &mut parsed.facts);
        *budget = budget
            .checked_sub(parsed.facts.len() - previous)
            .ok_or_else(syntax_budget)?;
        if descend && let Some(child) = node.named_child(0) {
            pending.push((child, owner));
        }
    }
    Ok(parsed)
}

fn syntax_budget() -> RunError {
    RunError::budget("Dependency parsing exceeded its limits. Select a narrower project folder.")
}

fn declaration(node: Node<'_>, text: &str) -> Option<Declaration> {
    if node.kind() == "impl_item" && node.child_by_field_name("trait").is_some() {
        let ty = node.child_by_field_name("type")?;
        return Some(Declaration {
            name: format!("impl {}", name_text(ty, text)?),
            kind: "implementation",
            at: SourceRange::from_node(ty),
            extent: SourceRange::from_node(node),
            default_export: false,
        });
    }
    let kind = match node.kind() {
        "function_item"
            if node
                .prev_named_sibling()
                .is_some_and(|attribute| source(attribute, text).trim() == "#[test]") =>
        {
            "test"
        }
        "function_item"
        | "function_signature_item"
        | "function_declaration"
        | "method_definition"
        | "method_signature" => "function",
        "struct_item" | "enum_item" | "class_declaration" | "enum_declaration" => "type",
        "trait_item" | "interface_declaration" => "interface",
        "type_item" | "type_alias_declaration" => "alias",
        "variable_declarator"
            if node.child_by_field_name("value").is_some_and(|value| {
                matches!(value.kind(), "arrow_function" | "function_expression")
            }) =>
        {
            "function"
        }
        _ => return None,
    };
    let name = node.child_by_field_name("name")?;
    let default_export = node.parent().is_some_and(|parent| {
        let mut cursor = parent.walk();
        parent.kind() == "export_statement"
            && parent
                .children(&mut cursor)
                .any(|child| child.kind() == "default")
    });
    Some(Declaration {
        name: name_text(name, text)?,
        kind,
        at: SourceRange::from_node(name),
        extent: SourceRange::from_node(node),
        default_export,
    })
}

fn collect(node: Node<'_>, text: &str, owner: Option<usize>, facts: &mut Vec<Fact>) -> bool {
    let mut push = |relation, target, origin| {
        facts.push(Fact {
            owner,
            relation,
            target,
            at: SourceRange::from_node(origin),
        })
    };
    match node.kind() {
        "import_statement" | "export_statement" if node.child_by_field_name("source").is_some() => {
            let Some(path) = node
                .child_by_field_name("source")
                .and_then(|value| literal(value, text))
            else {
                push(
                    Relation::Imports,
                    Target::Unknown("The module specifier requires evaluation."),
                    node,
                );
                return false;
            };
            push(
                Relation::Imports,
                Target::Import {
                    path: path.clone(),
                    member: None,
                    binding: None,
                },
                node,
            );
            let mut descendants = vec![node];
            for _ in 0..MAX_IMPORT_NODES {
                let Some(item) = descendants.pop() else { break };
                if matches!(item.kind(), "import_specifier" | "export_specifier") {
                    let member = item
                        .child_by_field_name("name")
                        .and_then(|name| name_text(name, text));
                    let binding = item
                        .child_by_field_name("alias")
                        .and_then(|name| name_text(name, text))
                        .or_else(|| member.clone());
                    if member.is_some() {
                        push(
                            Relation::Imports,
                            Target::Import {
                                path: path.clone(),
                                member,
                                binding,
                            },
                            item,
                        );
                    }
                } else if matches!(item.kind(), "import_clause" | "namespace_import") {
                    if let Some(alias) = item
                        .named_child(0)
                        .filter(|child| child.kind() == "identifier")
                        .and_then(|child| name_text(child, text))
                    {
                        push(
                            Relation::Imports,
                            Target::Import {
                                path: path.clone(),
                                member: (item.kind() == "import_clause").then(|| "default".into()),
                                binding: Some(alias),
                            },
                            item,
                        );
                    }
                    let mut cursor = item.walk();
                    descendants.extend(item.named_children(&mut cursor).take(MAX_IMPORT_NODES + 1));
                } else {
                    let mut cursor = item.walk();
                    descendants.extend(item.named_children(&mut cursor).take(MAX_IMPORT_NODES + 1));
                }
            }
            if !descendants.is_empty() {
                push(
                    Relation::Imports,
                    Target::Unknown("The import statement exceeded the inspection limit."),
                    node,
                );
            }
            false
        }
        "use_declaration" => {
            if let Some(argument) = node.child_by_field_name("argument") {
                rust_imports(argument, text, &mut push);
            }
            false
        }
        "mod_item" if node.child_by_field_name("body").is_none() => {
            if let Some(name) = node
                .child_by_field_name("name")
                .and_then(|node| name_text(node, text))
            {
                push(
                    Relation::Imports,
                    Target::Import {
                        path: format!("self::{name}"),
                        member: None,
                        binding: None,
                    },
                    node,
                );
            }
            false
        }
        "impl_item" => {
            if let Some(contract) = node.child_by_field_name("trait") {
                push(Relation::Implements, named_target(contract, text), contract);
                if let Some(ty) = node.child_by_field_name("type") {
                    push(Relation::References, named_target(ty, text), ty);
                }
            }
            true
        }
        "implements_clause" | "extends_clause" | "extends_type_clause" => {
            let relation = if node.kind() == "implements_clause" {
                Relation::Implements
            } else {
                Relation::Extends
            };
            let mut cursor = node.walk();
            for item in node
                .named_children(&mut cursor)
                .filter(|item| item.kind() != "type_arguments")
            {
                push(relation, named_target(item, text), item);
            }
            false
        }
        "call_expression" | "new_expression" => {
            let field = if node.kind() == "new_expression" {
                "constructor"
            } else {
                "function"
            };
            if let Some(call) = node.child_by_field_name(field) {
                let name = source(call, text);
                let relation = if field == "constructor" {
                    Relation::Instantiates
                } else {
                    Relation::Calls
                };
                if call.kind() == "import" || name == "require" {
                    let imported = node
                        .child_by_field_name("arguments")
                        .and_then(|args| args.named_child(0))
                        .and_then(|arg| literal(arg, text));
                    let target = imported.map_or(
                        Target::Unknown("The module path is computed at runtime."),
                        |path| Target::Import {
                            path,
                            member: None,
                            binding: None,
                        },
                    );
                    push(Relation::Imports, target, node);
                } else if matches!(name, "std::env::var" | "std::env::var_os" | "env::var") {
                    push(
                        Relation::Configuration,
                        Target::Unknown("The environment value is resolved at runtime."),
                        call,
                    );
                } else {
                    push(relation, named_target(call, text), call);
                }
            }
            true
        }
        "macro_invocation" => {
            let name = node
                .child_by_field_name("macro")
                .map(|name| source(name, text))
                .unwrap_or_default();
            let (relation, reason) = if matches!(name, "env" | "option_env") {
                (
                    Relation::Configuration,
                    "The environment value is resolved during compilation.",
                )
            } else {
                (
                    Relation::References,
                    "Macro expansion requires compiler or language-server evidence.",
                )
            };
            push(relation, Target::Unknown(reason), node);
            false
        }
        "member_expression" if source(node, text) == "process.env" => {
            push(
                Relation::Configuration,
                Target::Unknown("The environment value is resolved at runtime."),
                node,
            );
            true
        }
        "type_identifier" | "scoped_type_identifier" | "nested_type_identifier"
            if node.parent().is_some_and(|parent| {
                matches!(
                    parent.kind(),
                    "type_annotation"
                        | "parameter"
                        | "field_declaration"
                        | "function_item"
                        | "function_signature_item"
                        | "type_arguments"
                        | "generic_type"
                )
            }) =>
        {
            push(Relation::References, named_target(node, text), node);
            false
        }
        _ => true,
    }
}

fn rust_imports<'tree>(
    root: Node<'tree>,
    text: &str,
    push: &mut impl FnMut(Relation, Target, Node<'tree>),
) {
    let mut pending = vec![(root, String::new())];
    for _ in 0..MAX_IMPORT_NODES {
        let Some((node, prefix)) = pending.pop() else {
            break;
        };
        match node.kind() {
            "scoped_use_list" => {
                let path = node
                    .child_by_field_name("path")
                    .and_then(|path| name_text(path, text));
                if let (Some(path), Some(list)) = (path, node.child_by_field_name("list")) {
                    let prefix = format!("{prefix}{path}::");
                    if prefix.len() <= 240 {
                        pending.push((list, prefix));
                    }
                }
            }
            "use_list" => {
                let mut cursor = node.walk();
                pending.extend(
                    node.named_children(&mut cursor)
                        .take(MAX_IMPORT_NODES + 1)
                        .map(|entry| (entry, prefix.clone())),
                );
            }
            "use_wildcard" => push(
                Relation::Imports,
                Target::Unknown("A glob import needs name resolution."),
                node,
            ),
            _ => {
                let path = if node.kind() == "use_as_clause" {
                    node.child_by_field_name("path")
                        .and_then(|path| name_text(path, text))
                } else {
                    name_text(node, text)
                };
                if let Some(path) = path {
                    let binding = node
                        .child_by_field_name("alias")
                        .and_then(|alias| name_text(alias, text))
                        .or_else(|| path.rsplit("::").next().map(str::to_owned));
                    push(
                        Relation::Imports,
                        Target::Import {
                            path: format!("{prefix}{path}"),
                            member: None,
                            binding,
                        },
                        node,
                    );
                }
            }
        }
    }
    if !pending.is_empty() {
        push(
            Relation::Imports,
            Target::Unknown("The import statement exceeded the inspection limit."),
            root,
        );
    }
}

fn named_target(node: Node<'_>, text: &str) -> Target {
    let target = match node.kind() {
        "generic_function" => node.child_by_field_name("function"),
        "generic_type" => node
            .child_by_field_name("type")
            .or_else(|| node.child_by_field_name("name")),
        _ => Some(node),
    };
    target.and_then(|node| name_text(node, text)).map_or(
        Target::Unknown("The target depends on a computed expression."),
        Target::Name,
    )
}

fn source<'a>(node: Node<'_>, text: &'a str) -> &'a str {
    text.get(node.byte_range()).unwrap_or_default()
}

fn name_text(node: Node<'_>, text: &str) -> Option<String> {
    let name = source(node, text).trim();
    (!name.is_empty()
        && name.len() <= 240
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '$' | ':' | '.' | '#')))
    .then(|| name.trim_start_matches("r#").to_owned())
}

fn literal(node: Node<'_>, text: &str) -> Option<String> {
    if node.kind() != "string" {
        return None;
    }
    let text = source(node, text);
    let literal = text
        .strip_prefix('"')
        .and_then(|text| text.strip_suffix('"'))
        .or_else(|| {
            text.strip_prefix('\'')
                .and_then(|text| text.strip_suffix('\''))
        })?;
    (!literal.is_empty()
        && literal.len() <= 240
        && !literal.contains('\\')
        && crate::repository::safe_source_name(literal))
    .then(|| literal.to_owned())
}
