use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use tree_sitter::{ParseOptions, ParseState, Parser};

use super::super::{RunError, likely_secret};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct IndependentReview {
    reviewer: String,
    patch_sha256: String,
    pub approved: bool,
    findings: Vec<Finding>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Finding {
    line: usize,
    quote: String,
    detail: String,
}

impl IndependentReview {
    pub fn validate(&self, patch_sha256: &str, after: &str) -> Result<(), RunError> {
        let lines: Vec<_> = after.lines().collect();
        if self.patch_sha256 != patch_sha256
            || !valid_text(&self.reviewer, 100)
            || self.findings.is_empty()
            || self.findings.len() > 8
            || self.findings.iter().any(|finding| {
                !valid_text(&finding.quote, 160)
                    || !valid_text(&finding.detail, 240)
                    || !finding
                        .line
                        .checked_sub(1)
                        .and_then(|line| lines.get(line))
                        .is_some_and(|line| line.contains(&finding.quote))
            })
        {
            return Err(RunError::invalid(
                "invalid_independent_review",
                "Independent review must match the patch fingerprint and cite exact replacement source.",
            ));
        }
        Ok(())
    }
}

pub(super) fn valid_text(value: &str, max: usize) -> bool {
    !value.trim().is_empty()
        && value.len() <= max
        && !value.chars().any(char::is_control)
        && !likely_secret(value)
}

#[derive(Serialize)]
pub(super) struct StaticReview {
    pub syntax_valid: bool,
    pub public_surface: &'static str,
    pub public_changes: Vec<PublicChange>,
}

#[derive(Clone, Serialize)]
struct Declaration {
    line: usize,
    kind: String,
    name: String,
}

#[derive(Serialize)]
pub(super) struct PublicChange {
    revision: &'static str,
    #[serde(flatten)]
    declaration: Declaration,
}

pub(super) fn inspect(before: &str, after: &str) -> Result<StaticReview, RunError> {
    let before = declarations(before)?;
    let after = declarations(after)?;
    let syntax_valid = after.is_some();
    let (Some(before), Some(after)) = (before, after) else {
        return Ok(StaticReview {
            syntax_valid,
            public_surface: "unknown",
            public_changes: Vec::new(),
        });
    };
    let public_changes: Vec<_> = [("before", &before, &after), ("after", &after, &before)]
        .into_iter()
        .flat_map(|(revision, declarations, other)| {
            declarations
                .iter()
                .filter(move |(key, _)| !other.contains_key(*key))
                .map(move |(_, declaration)| PublicChange {
                    revision,
                    declaration: declaration.clone(),
                })
        })
        .take(12)
        .collect();
    Ok(StaticReview {
        syntax_valid,
        public_surface: if public_changes.is_empty() {
            "unchanged"
        } else {
            "changed"
        },
        public_changes,
    })
}

fn declarations(text: &str) -> Result<Option<BTreeMap<String, Declaration>>, RunError> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .map_err(|_| RunError::io("Could not initialize the Rust review parser."))?;
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut expired = |_: &ParseState| Instant::now() >= deadline;
    let Some(tree) = parser.parse_with_options(
        &mut |offset, _| text.as_bytes().get(offset..).unwrap_or_default(),
        None,
        Some(ParseOptions::new().progress_callback(&mut expired)),
    ) else {
        return Ok(None);
    };
    let root = tree.root_node();
    if root.has_error() {
        return Ok(None);
    }
    let mut result = BTreeMap::new();
    let mut stack = vec![(root, String::new(), false)];
    while let Some((node, owner, public_trait)) = stack.pop() {
        if Instant::now() >= deadline || result.len() >= 4096 {
            return Ok(None);
        }
        let kind = node.kind();
        let name = node
            .child_by_field_name("name")
            .and_then(|name| text.get(name.byte_range()))
            .or_else(|| (kind == "use_declaration").then_some("use"));
        let mut cursor = node.walk();
        let visible = public_trait
            || node.named_children(&mut cursor).any(|child| {
                child.kind() == "visibility_modifier" && text.get(child.byte_range()) == Some("pub")
            });
        if visible
            && let Some(name) = name
            && matches!(
                kind,
                "function_item"
                    | "function_signature_item"
                    | "struct_item"
                    | "enum_item"
                    | "union_item"
                    | "trait_item"
                    | "type_item"
                    | "associated_type"
                    | "const_item"
                    | "static_item"
                    | "mod_item"
                    | "use_declaration"
            )
        {
            let end = match kind {
                "function_item" | "mod_item" | "trait_item" => node
                    .child_by_field_name("body")
                    .map_or(node.end_byte(), |body| body.start_byte()),
                _ => node.end_byte(),
            };
            let mut first = node;
            while let Some(attribute) = first.prev_named_sibling()
                && attribute.kind() == "attribute_item"
            {
                first = attribute;
            }
            let signature = text
                .get(first.start_byte()..end)
                .unwrap_or_default()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            result.insert(
                format!("{owner}/{signature}"),
                Declaration {
                    kind: kind.into(),
                    name: name.into(),
                    line: node.start_position().row + 1,
                },
            );
        }
        let child_owner = match kind {
            "impl_item" | "mod_item" | "trait_item" => {
                let end = node
                    .child_by_field_name("body")
                    .map_or(node.end_byte(), |body| body.start_byte());
                format!(
                    "{owner}/{}",
                    text.get(node.start_byte()..end).unwrap_or_default().trim()
                )
            }
            _ => owner,
        };
        if matches!(
            kind,
            "source_file" | "impl_item" | "mod_item" | "trait_item" | "declaration_list"
        ) {
            let mut cursor = node.walk();
            let trait_scope =
                (kind == "trait_item" && visible) || (kind == "declaration_list" && public_trait);
            stack.extend(
                node.named_children(&mut cursor)
                    .map(|child| (child, child_owner.clone(), trait_scope)),
            );
        }
    }
    Ok(Some(result))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguishes_function_body_changes_from_public_contract_changes() {
        let before = "pub fn value() -> u64 { 1 }\npub trait Contract { fn call(&self); }\n";
        let body = before.replace("{ 1 }", "{ 2 }");
        let matched = inspect(before, &body).unwrap();
        assert_eq!(matched.public_surface, "unchanged");
        let signature = before.replace("fn call(&self);", "fn call(&self, value: u64);");
        let changed = inspect(before, &signature).unwrap();
        assert_eq!(changed.public_surface, "changed");
        assert!(
            changed
                .public_changes
                .iter()
                .all(|change| change.declaration.line == 2)
        );
    }
}
