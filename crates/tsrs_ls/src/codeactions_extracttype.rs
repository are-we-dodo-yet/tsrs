use std::sync::Arc;

use tsrs_ast::{self as ast, FindAncestorResult, Kind, Node, SourceFile, SymbolFlags};
use tsrs_checker::Checker;
use tsrs_core::collections::OrderedMap;
use tsrs_core::context::Context;
use tsrs_core::{P, alloc_str};
use tsrs_diagnostics as diagnostics;
use tsrs_lsproto as lsproto;
use tsrs_printer::EmitFlags;
use tsrs_scanner as scanner;

use crate::astnav;
use crate::change::{self, LeadingTriviaOption, NodeOptions, TrailingTriviaOption};
use crate::codeactions_refactor::{
    RefactorAction, RefactorContext, RefactorProvider, disabled_action, get_rename_location,
    get_unique_name, rename_position_after_edits,
};

// Port of TypeScript 6.0 src/services/refactors/extractType.ts; the Go language service has no counterpart
// yet. "Extract to typedef" is not ported: nothing is offered in a JavaScript file. The new declaration is
// printed from a synthesized copy of the selection, so comments inside the selection are not carried over.
const EXTRACT_TO_TYPE_ALIAS_KIND: lsproto::CodeActionKind =
    lsproto::CodeActionKind("refactor.extract.type");
const EXTRACT_TO_INTERFACE_KIND: lsproto::CodeActionKind =
    lsproto::CodeActionKind("refactor.extract.interface");

pub static EXTRACT_TYPE_PROVIDER: std::sync::LazyLock<RefactorProvider> =
    std::sync::LazyLock::new(|| RefactorProvider {
        kinds: &[EXTRACT_TO_TYPE_ALIAS_KIND, EXTRACT_TO_INTERFACE_KIND],
        get_refactor_actions: get_refactor_actions_to_extract_type,
    });

struct ExtractInfo {
    selection: Vec<P<Node>>,
    is_list: bool,
    enclosing_node: P<Node>,
    type_parameters: Vec<P<Node>>,
    type_elements: Option<Vec<P<Node>>>,
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "Provider callbacks share a fallible signature; this one cannot fail."
)]
fn get_refactor_actions_to_extract_type(
    context: &Context,
    refactor_context: &RefactorContext,
) -> Result<Vec<RefactorAction>, lsproto::Error> {
    let source_file = refactor_context.source_file;
    if ast::is_source_file_js(source_file) {
        return Ok(Vec::new());
    }
    let mut checker = refactor_context.program.get_type_checker_for_file(context, source_file);
    let invoked = refactor_context.trigger_kind == Some(lsproto::CodeActionTriggerKind::INVOKED);
    if let Err(error) = get_range_to_extract(refactor_context, &mut checker, invoked) {
        return Ok(vec![
            disabled_action(
                diagnostics::EXTRACT_TO_TYPE_ALIAS.localize(&[]),
                EXTRACT_TO_TYPE_ALIAS_KIND,
                &error,
            ),
            disabled_action(
                diagnostics::EXTRACT_TO_INTERFACE.localize(&[]),
                EXTRACT_TO_INTERFACE_KIND,
                &error,
            ),
        ]);
    }
    let Ok(info) = get_range_to_extract(refactor_context, &mut checker, true) else {
        return Ok(Vec::new());
    };

    let name = get_unique_name("NewType", source_file);
    let mut actions = Vec::new();
    if let Some(action) = extract_action(context, refactor_context, &info, &name, false) {
        actions.push(action);
    }
    if info.type_elements.is_some()
        && let Some(action) = extract_action(context, refactor_context, &info, &name, true)
    {
        actions.push(action);
    }
    Ok(actions)
}

fn extract_action(
    context: &Context,
    refactor_context: &RefactorContext,
    info: &ExtractInfo,
    name: &str,
    to_interface: bool,
) -> Option<RefactorAction> {
    let source_file = refactor_context.source_file;
    let mut change_tracker = change::new_tracker(
        context,
        &refactor_context.program.options(),
        refactor_context.ls.format_options(),
        Arc::clone(&refactor_context.ls.converters),
    );
    if to_interface {
        do_interface_change(&mut change_tracker, source_file, name, info);
    } else {
        do_type_alias_change(&mut change_tracker, source_file, name, info);
    }
    let (mut changes, unmappable) = change_tracker.get_changes();
    if !unmappable.is_empty() {
        return None;
    }
    let file_changes = changes
        .shift_remove(crate::lsconv::Script::original_file_name(&source_file))
        .unwrap_or_default();
    if file_changes.is_empty() {
        return None;
    }
    let rename_position = get_rename_location(
        refactor_context.ls,
        source_file,
        &file_changes,
        name,
    )
    .map(|location| {
        rename_position_after_edits(refactor_context.ls, source_file, &file_changes, location)
    });
    let mut lsp_changes = OrderedMap::default();
    lsp_changes.insert(refactor_context.uri.clone(), file_changes);
    let (description, kind) = if to_interface {
        (diagnostics::EXTRACT_TO_INTERFACE.localize(&[]), EXTRACT_TO_INTERFACE_KIND)
    } else {
        (diagnostics::EXTRACT_TO_TYPE_ALIAS.localize(&[]), EXTRACT_TO_TYPE_ALIAS_KIND)
    };
    Some(RefactorAction {
        description,
        kind,
        edit: lsproto::WorkspaceEdit { changes: Some(lsp_changes), ..Default::default() },
        rename_position,
        ..Default::default()
    })
}

fn node_end(node: P<Node>) -> u32 {
    node.end().expect_source("parsed nodes have source positions")
}

fn is_union_or_intersection(node: Option<P<Node>>) -> bool {
    node.is_some_and(|node| matches!(node.kind(), Kind::UnionType | Kind::IntersectionType))
}

fn node_overlaps_with_start_end(
    node: P<Node>,
    source_file: P<SourceFile>,
    start: u32,
    end: u32,
) -> bool {
    let overlap_start = astnav::get_start_of_node(node, source_file, false).max(start);
    let overlap_end = node_end(node).min(end);
    overlap_start < overlap_end
}

fn range_contains_skip_trivia(
    range: (u32, u32),
    node: (u32, u32),
    source_file: P<SourceFile>,
) -> bool {
    range.0 <= scanner::skip_trivia(source_file.text(), node.0) && node.1 <= range.1
}

fn full_range(node: P<Node>) -> (u32, u32) {
    (node.pos().expect_source("parsed nodes have source positions"), node_end(node))
}

fn get_range_to_extract(
    refactor_context: &RefactorContext,
    checker: &mut Checker,
    consider_empty_spans: bool,
) -> Result<ExtractInfo, String> {
    let source_file = refactor_context.source_file;
    let span = refactor_context.span;
    let range = (
        span.pos().expect_source("refactor spans have source positions"),
        span.end().expect_source("refactor spans have source positions"),
    );
    let is_cursor_request = range.0 == range.1 && consider_empty_spans;
    let not_a_type_node = || diagnostics::SELECTION_IS_NOT_A_VALID_TYPE_NODE.localize(&[]);
    let no_type = || diagnostics::NO_TYPE_COULD_BE_EXTRACTED_FROM_THIS_TYPE_NODE.localize(&[]);
    let first_type =
        get_first_type_at(source_file, range, is_cursor_request).ok_or_else(not_a_type_node)?;
    let enclosing_node = ast::find_ancestor(first_type, ast::is_statement).ok_or_else(no_type)?;
    let expanded_first_type = ast::find_ancestor_or_quit(first_type, |node| {
        if node == enclosing_node {
            FindAncestorResult::Quit
        } else if is_union_or_intersection(node.parent()) {
            FindAncestorResult::True
        } else {
            FindAncestorResult::False
        }
    })
    .unwrap_or(first_type);
    if !ast::is_type_node(expanded_first_type) {
        return Err(not_a_type_node());
    }

    let mut type_list = Vec::new();
    if let Some(parent) = expanded_first_type.parent()
        && is_union_or_intersection(Some(parent))
        && range.1 > node_end(first_type)
    {
        let types = if parent.kind() == Kind::UnionType {
            parent.as_union_type_node().types()
        } else {
            parent.as_intersection_type_node().types()
        };
        type_list.extend(types.nodes().iter().copied().filter(|&type_node| {
            node_overlaps_with_start_end(type_node, source_file, range.0, range.1)
        }));
    }
    let is_list = type_list.len() > 1;
    let selection = if is_list { type_list } else { vec![expanded_first_type] };

    let type_parameters = collect_type_parameters(checker, &selection, enclosing_node, source_file)
        .ok_or_else(no_type)?;
    let type_elements = flatten_type_literal_node_reference(&selection, is_list);
    Ok(ExtractInfo { selection, is_list, enclosing_node, type_parameters, type_elements })
}

fn get_first_type_at(
    source_file: P<SourceFile>,
    range: (u32, u32),
    is_cursor_request: bool,
) -> Option<P<Node>> {
    let tokens = [
        astnav::get_token_at_position(source_file, range.0),
        astnav::get_touching_token(source_file, range.0),
    ];
    for current in tokens {
        let overlapping_range =
            node_overlaps_with_start_end(current, source_file, range.0, range.1);
        let first_type = ast::find_ancestor(current, |node| {
            node.parent().is_some_and(|parent| {
                ast::is_type_node(node)
                    && !range_contains_skip_trivia(range, full_range(parent), source_file)
                    && (is_cursor_request || overlapping_range)
            })
        });
        if first_type.is_some() {
            return first_type;
        }
    }
    None
}

fn flatten_type_literal_node_reference(
    selection: &[P<Node>],
    is_list: bool,
) -> Option<Vec<P<Node>>> {
    if is_list {
        let mut result = Vec::new();
        for &type_node in selection {
            result.extend(flatten_type_literal_node(type_node)?);
        }
        return Some(result);
    }
    flatten_type_literal_node(selection[0])
}

fn flatten_type_literal_node(selection: P<Node>) -> Option<Vec<P<Node>>> {
    match selection.kind() {
        Kind::IntersectionType => {
            let mut result = Vec::new();
            let mut seen: Vec<&str> = Vec::new();
            for &type_node in selection.as_intersection_type_node().types().nodes() {
                let members = flatten_type_literal_node(type_node)?;
                for &member in &members {
                    let name = member.name().and_then(name_from_property_name)?;
                    if seen.contains(&name) {
                        return None;
                    }
                    seen.push(name);
                }
                result.extend(members);
            }
            Some(result)
        }
        Kind::ParenthesizedType => flatten_type_literal_node(selection.type_node()?),
        Kind::TypeLiteral => Some(selection.members().to_vec()),
        _ => None,
    }
}

fn name_from_property_name(name: P<Node>) -> Option<&'static str> {
    match name.kind() {
        Kind::ComputedPropertyName => {
            let expression = name.expression()?;
            ast::is_string_or_numeric_literal_like(expression).then(|| expression.text())
        }
        _ => Some(name.text()),
    }
}

fn collect_type_parameters(
    checker: &mut Checker,
    selection: &[P<Node>],
    enclosing_node: P<Node>,
    source_file: P<SourceFile>,
) -> Option<Vec<P<Node>>> {
    let selection_range = (
        astnav::get_start_of_node(selection[0], source_file, false),
        node_end(selection[selection.len() - 1]),
    );
    let mut collector = TypeParameterCollector {
        checker,
        enclosing_range: full_range(enclosing_node),
        selection_range,
        source_file,
        result: Vec::new(),
    };
    for &type_node in selection {
        if collector.visit(type_node) {
            return None;
        }
    }
    Some(collector.result)
}

struct TypeParameterCollector<'a> {
    checker: &'a mut Checker,
    enclosing_range: (u32, u32),
    selection_range: (u32, u32),
    source_file: P<SourceFile>,
    result: Vec<P<Node>>,
}

impl TypeParameterCollector<'_> {
    fn contains(&self, range: (u32, u32), node: P<Node>) -> bool {
        range_contains_skip_trivia(range, full_range(node), self.source_file)
    }

    fn visit(&mut self, node: P<Node>) -> bool {
        match node.kind() {
            Kind::TypeReference => {
                let type_name = node.as_type_reference_node().type_name();
                if ast::is_identifier(type_name) {
                    let symbol = self.checker.resolve_name_exported(
                        type_name.text(),
                        type_name,
                        SymbolFlags::TypeParameter,
                        true,
                    );
                    let declarations = symbol.map_or(&[][..], |symbol| symbol.declarations());
                    for &declaration in declarations {
                        if declaration.kind() != Kind::TypeParameter
                            || ast::get_source_file_of_node(declaration) != Some(self.source_file)
                        {
                            continue;
                        }
                        let same_name =
                            declaration.name().is_some_and(|name| name.text() == type_name.text());
                        if same_name
                            && range_contains_skip_trivia(
                                full_range(declaration),
                                self.selection_range,
                                self.source_file,
                            )
                        {
                            return true;
                        }
                        if self.contains(self.enclosing_range, declaration)
                            && !self.contains(self.selection_range, declaration)
                        {
                            if !self.result.contains(&declaration) {
                                self.result.push(declaration);
                            }
                            break;
                        }
                    }
                }
            }
            Kind::InferType => {
                let source_file = self.source_file;
                let conditional_type = ast::find_ancestor(node, |ancestor| {
                    ancestor.kind() == Kind::ConditionalType
                        && range_contains_skip_trivia(
                            full_range(ancestor.as_conditional_type_node().extends_type()),
                            full_range(node),
                            source_file,
                        )
                });
                if conditional_type
                    .is_none_or(|conditional| !self.contains(self.selection_range, conditional))
                {
                    return true;
                }
            }
            Kind::TypePredicate | Kind::ThisType => {
                let function_like = ast::find_ancestor(node.parent(), ast::is_function_like);
                if let Some(function_like) = function_like
                    && let Some(return_type) = function_like.type_node()
                    && self.contains(full_range(return_type), node)
                    && !self.contains(self.selection_range, function_like)
                {
                    return true;
                }
            }
            Kind::TypeQuery => {
                let expr_name = node.as_type_query_node().expr_name();
                if ast::is_identifier(expr_name) {
                    let symbol = self.checker.resolve_name_exported(
                        expr_name.text(),
                        expr_name,
                        SymbolFlags::Value,
                        false,
                    );
                    if let Some(declaration) = symbol.and_then(|symbol| symbol.value_declaration())
                        && self.contains(self.enclosing_range, declaration)
                        && !self.contains(self.selection_range, declaration)
                    {
                        return true;
                    }
                } else if expr_name.kind() == Kind::QualifiedName
                    && ast::is_this_identifier(expr_name.as_qualified_name().left())
                    && node
                        .parent()
                        .is_some_and(|parent| !self.contains(self.selection_range, parent))
                {
                    return true;
                }
            }
            _ => {}
        }
        node.for_each_child(&mut |child| self.visit(child))
    }
}

fn is_single_line(source_file: P<SourceFile>, node: P<Node>) -> bool {
    let (pos, end) = full_range(node);
    !source_file.text()[pos as usize..end as usize].contains('\n')
}

fn collect_tuples(source_file: P<SourceFile>, node: P<Node>, single_line: &mut Vec<bool>) {
    if node.kind() == Kind::TupleType {
        single_line.push(is_single_line(source_file, node));
    }
    node.for_each_child(&mut |child| {
        collect_tuples(source_file, child, single_line);
        false
    });
}

fn mark_tuples(
    change_tracker: &change::Tracker,
    node: P<Node>,
    single_line: &mut std::slice::Iter<bool>,
) {
    if node.kind() == Kind::TupleType && single_line.next().copied().unwrap_or(false) {
        change_tracker.emit_context.add_emit_flags(node, EmitFlags::SingleLine);
    }
    node.for_each_child(&mut |child| {
        mark_tuples(change_tracker, child, single_line);
        false
    });
}

fn clone_type_node(
    change_tracker: &change::Tracker,
    source_file: P<SourceFile>,
    node: P<Node>,
) -> P<Node> {
    let mut single_line = Vec::new();
    collect_tuples(source_file, node, &mut single_line);
    let clone = change_tracker.deep_clone_node(Some(node)).expect("cloning a node yields a node");
    mark_tuples(change_tracker, clone, &mut single_line.iter());
    clone
}

fn new_type_reference(
    change_tracker: &change::Tracker,
    name: &str,
    type_parameters: &[P<Node>],
) -> P<Node> {
    let arguments = type_parameters
        .iter()
        .filter_map(|type_parameter| type_parameter.name())
        .map(|type_parameter_name| {
            change_tracker.new_type_reference_node(
                change_tracker.new_identifier(type_parameter_name.text()),
                None,
            )
        })
        .collect::<Vec<_>>();
    let arguments =
        if arguments.is_empty() { None } else { Some(change_tracker.new_node_list(arguments)) };
    change_tracker
        .new_type_reference_node(change_tracker.new_identifier(alloc_str(name)), arguments)
}

fn replace_selection(
    change_tracker: &mut change::Tracker,
    source_file: P<SourceFile>,
    name: &str,
    info: &ExtractInfo,
) {
    let reference = new_type_reference(change_tracker, name, &info.type_parameters);
    change_tracker.replace_node_range(
        source_file,
        info.selection[0],
        info.selection[info.selection.len() - 1],
        reference,
        NodeOptions {
            leading_trivia_option: LeadingTriviaOption::Exclude,
            trailing_trivia_option: TrailingTriviaOption::ExcludeWhitespace,
            ..Default::default()
        },
    );
}

fn do_type_alias_change(
    change_tracker: &mut change::Tracker,
    source_file: P<SourceFile>,
    name: &str,
    info: &ExtractInfo,
) {
    let clones = info
        .selection
        .iter()
        .map(|&type_node| clone_type_node(change_tracker, source_file, type_node))
        .collect::<Vec<_>>();
    let new_type_node = if info.is_list {
        let types = change_tracker.new_node_list(clones);
        if info.selection[0].parent().is_some_and(|parent| parent.kind() == Kind::UnionType) {
            change_tracker.new_union_type_node(types)
        } else {
            change_tracker.new_intersection_type_node(types)
        }
    } else {
        clones[0]
    };
    let type_parameters = info
        .type_parameters
        .iter()
        .map(|&type_parameter| {
            let clone = clone_type_node(change_tracker, source_file, type_parameter);
            let data = clone.as_type_parameter_declaration();
            change_tracker.new_type_parameter_declaration(
                data.modifiers(),
                data.name,
                data.constraint,
                None,
                None,
            )
        })
        .collect::<Vec<_>>();
    let type_parameters = if type_parameters.is_empty() {
        None
    } else {
        Some(change_tracker.new_node_list(type_parameters))
    };
    let declaration = change_tracker.new_type_alias_declaration(
        None,
        change_tracker.new_identifier(alloc_str(name)),
        type_parameters,
        Some(new_type_node),
    );
    change_tracker.insert_node_before(
        source_file,
        info.enclosing_node,
        declaration,
        true,
        LeadingTriviaOption::default(),
    );
    replace_selection(change_tracker, source_file, name, info);
}

fn do_interface_change(
    change_tracker: &mut change::Tracker,
    source_file: P<SourceFile>,
    name: &str,
    info: &ExtractInfo,
) {
    let Some(type_elements) = &info.type_elements else {
        return;
    };
    let members = type_elements
        .iter()
        .map(|&member| clone_type_node(change_tracker, source_file, member))
        .collect::<Vec<_>>();
    let type_parameters = info
        .type_parameters
        .iter()
        .map(|&type_parameter| clone_type_node(change_tracker, source_file, type_parameter))
        .collect::<Vec<_>>();
    let type_parameters = if type_parameters.is_empty() {
        None
    } else {
        Some(change_tracker.new_node_list(type_parameters))
    };
    let declaration = change_tracker.new_interface_declaration(
        None,
        change_tracker.new_identifier(alloc_str(name)),
        type_parameters,
        None,
        change_tracker.new_node_list(members),
    );
    change_tracker.insert_node_before(
        source_file,
        info.enclosing_node,
        declaration,
        true,
        LeadingTriviaOption::default(),
    );
    replace_selection(change_tracker, source_file, name, info);
}
