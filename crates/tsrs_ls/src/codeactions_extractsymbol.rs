use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use rustc_hash::FxHashMap;
use tsrs_ast::{
    self as ast, Kind, ModifierFlags, Node, NodeFactory, NodeFlags, SourceFile, Symbol,
};
use tsrs_checker::{self as checker, Checker, ContextFlags, Flags, InternalFlags, NodeBuilder};
use tsrs_core::collections::OrderedMap;
use tsrs_core::context::Context;
use tsrs_core::{P, TextRange};
use tsrs_diagnostics as diagnostics;
use tsrs_lsproto as lsproto;
use tsrs_printer::{EmitContext, EmitFlags};
use tsrs_scanner as scanner;

use crate::astnav;
use crate::change::{self, LeadingTriviaOption, NodeOptions};
use crate::codeactions_refactor::{
    RefactorAction, RefactorContext, RefactorProvider, rename_position_after_edits,
};

// Port of TypeScript 6.0 src/services/refactors/extractSymbol.ts; the Go language service has no counterpart
// yet. Not ported: JavaScript files (no actions are offered there) and auto-imports for the types of generated
// parameters.
const EXTRACT_FUNCTION_KIND: lsproto::CodeActionKind =
    lsproto::CodeActionKind("refactor.extract.function");
const EXTRACT_CONSTANT_KIND: lsproto::CodeActionKind =
    lsproto::CodeActionKind("refactor.extract.constant");

pub static EXTRACT_SYMBOL_PROVIDER: std::sync::LazyLock<RefactorProvider> =
    std::sync::LazyLock::new(|| RefactorProvider {
        kinds: &[EXTRACT_CONSTANT_KIND, EXTRACT_FUNCTION_KIND],
        get_refactor_actions: get_refactor_actions_to_extract_symbol,
    });

const CANNOT_EXTRACT_RANGE: &str = "Cannot extract range.";
const CANNOT_EXTRACT_IMPORT: &str = "Cannot extract import statement.";
const CANNOT_EXTRACT_SUPER: &str = "Cannot extract super call.";
const CANNOT_EXTRACT_JSDOC: &str = "Cannot extract JSDoc.";
const CANNOT_EXTRACT_EMPTY: &str = "Cannot extract empty range.";
const EXPRESSION_EXPECTED: &str = "expression expected.";
const USELESS_CONSTANT_TYPE: &str = "No reason to extract constant of type.";
const STATEMENT_OR_EXPRESSION_EXPECTED: &str = "Statement or expression expected.";
const CANNOT_EXTRACT_RANGE_CONTAINING_CONDITIONAL_BREAK_OR_CONTINUE_STATEMENTS: &str =
    "Cannot extract range containing conditional break or continue statements.";
const CANNOT_EXTRACT_RANGE_CONTAINING_CONDITIONAL_RETURN_STATEMENT: &str =
    "Cannot extract range containing conditional return statement.";
const CANNOT_EXTRACT_RANGE_CONTAINING_LABELED_BREAK_OR_CONTINUE_STATEMENT_WITH_TARGET_OUTSIDE_OF_THE_RANGE: &str =
    "Cannot extract range containing labeled break or continue with target outside of the range.";
const CANNOT_EXTRACT_RANGE_THAT_CONTAINS_WRITES_TO_REFERENCES_LOCATED_OUTSIDE_OF_THE_TARGET_RANGE_IN_GENERATORS: &str =
    "Cannot extract range containing writes to references located outside of the target range in generators.";
const TYPE_WILL_NOT_BE_VISIBLE_IN_THE_NEW_SCOPE: &str = "Type will not visible in the new scope.";
const FUNCTION_WILL_NOT_BE_VISIBLE_IN_THE_NEW_SCOPE: &str =
    "Function will not visible in the new scope.";
const CANNOT_EXTRACT_IDENTIFIER: &str = "Select more than a single identifier.";
const CANNOT_EXTRACT_EXPORTED_ENTITY: &str = "Cannot extract exported declaration";
const CANNOT_WRITE_IN_EXPRESSION: &str =
    "Cannot write back side-effects when extracting an expression";
const CANNOT_EXTRACT_READONLY_PROPERTY_INITIALIZER_OUTSIDE_CONSTRUCTOR: &str =
    "Cannot move initialization of read-only class property outside of the constructor";
const CANNOT_EXTRACT_AMBIENT_BLOCK: &str = "Cannot extract code from ambient contexts";
const CANNOT_ACCESS_VARIABLES_FROM_NESTED_SCOPES: &str =
    "Cannot access variables from nested scopes";
const CANNOT_EXTRACT_TO_EXPRESSION_ARROW_FUNCTION: &str =
    "Cannot extract constant to an arrow function without a block";
const CANNOT_EXTRACT_FUNCTIONS_CONTAINING_THIS_TO_METHOD: &str =
    "Cannot extract functions containing this to method";

const HAS_RETURN: u8 = 1 << 0;
const IS_GENERATOR: u8 = 1 << 1;
const IS_ASYNC_FUNCTION: u8 = 1 << 2;
const USES_THIS: u8 = 1 << 3;
const USES_THIS_IN_FUNCTION: u8 = 1 << 4;
const IN_STATIC_REGION: u8 = 1 << 5;

const PERMIT_BREAK: u8 = 1 << 0;
const PERMIT_CONTINUE: u8 = 1 << 1;
const PERMIT_RETURN: u8 = 1 << 2;

enum Range {
    Expression(P<Node>),
    Statements(Vec<P<Node>>),
}

struct TargetRange {
    range: Range,
    facts: u8,
    this_node: Option<P<Node>>,
}

impl TargetRange {
    fn first(&self) -> P<Node> {
        match &self.range {
            Range::Expression(node) => *node,
            Range::Statements(statements) => statements[0],
        }
    }

    fn last(&self) -> P<Node> {
        match &self.range {
            Range::Expression(node) => *node,
            Range::Statements(statements) => statements[statements.len() - 1],
        }
    }

    fn has(&self, fact: u8) -> bool {
        self.facts & fact != 0
    }
}

fn pos(node: P<Node>) -> u32 {
    node.pos().expect_source("parsed nodes have source positions")
}

fn end(node: P<Node>) -> u32 {
    node.end().expect_source("parsed nodes have source positions")
}

fn node_text(source_file: P<SourceFile>, node: P<Node>) -> &'static str {
    &source_file.text()
        [astnav::get_start_of_node(node, source_file, false) as usize..end(node) as usize]
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "Provider callbacks share a fallible signature; this one cannot fail."
)]
fn get_refactor_actions_to_extract_symbol(
    context: &Context,
    refactor_context: &RefactorContext,
) -> Result<Vec<RefactorAction>, lsproto::Error> {
    let source_file = refactor_context.source_file;
    if ast::is_source_file_js(source_file) {
        return Ok(Vec::new());
    }
    let (Some(span_start), Some(span_end)) =
        (refactor_context.span.source_pos(), refactor_context.span.source_end())
    else {
        return Ok(Vec::new());
    };
    let invoked = refactor_context.trigger_kind == Some(lsproto::CodeActionTriggerKind::INVOKED);
    let target_range = match get_range_to_extract(source_file, span_start, span_end, invoked) {
        Ok(target_range) => target_range,
        Err(reason) => {
            return Ok(vec![
                RefactorAction {
                    description: diagnostics::EXTRACT_FUNCTION.localize(&[]),
                    kind: EXTRACT_FUNCTION_KIND,
                    disabled_reason: Some(reason.to_string()),
                    ..Default::default()
                },
                RefactorAction {
                    description: diagnostics::EXTRACT_CONSTANT.localize(&[]),
                    kind: EXTRACT_CONSTANT_KIND,
                    disabled_reason: Some(reason.to_string()),
                    ..Default::default()
                },
            ]);
        }
    };

    let mut type_checker = refactor_context.program.get_type_checker_for_file(context, source_file);
    let scopes = collect_enclosing_scopes(&target_range);
    let reads_and_writes =
        collect_reads_and_writes(&target_range, &scopes, source_file, &mut type_checker);

    let mut function_actions: Vec<RefactorAction> = Vec::new();
    let mut innermost_error_function_action = None;
    let mut constant_actions: Vec<RefactorAction> = Vec::new();
    let mut innermost_error_constant_action = None;
    for (index, &scope) in scopes.iter().enumerate() {
        let (function_description, constant_description) =
            get_descriptions(source_file, scope, index);
        let extraction = Extraction {
            context,
            refactor_context,
            target_range: &target_range,
            scope,
            usages: &reads_and_writes.usages_per_scope[index],
        };
        if let Some(&reason) = reads_and_writes.function_errors_per_scope[index].first() {
            if innermost_error_function_action.is_none() {
                innermost_error_function_action = Some(RefactorAction {
                    description: function_description,
                    kind: EXTRACT_FUNCTION_KIND,
                    disabled_reason: Some(reason.to_string()),
                    ..Default::default()
                });
            }
        } else if !function_actions.iter().any(|action| action.description == function_description)
            && let Some((edit, rename_position)) = extraction.extract_function(
                &mut type_checker,
                &reads_and_writes.exposed_variable_declarations,
            )
        {
            function_actions.push(RefactorAction {
                description: function_description,
                kind: EXTRACT_FUNCTION_KIND,
                edit,
                disabled_reason: None,
                rename_position,
            });
        }
        if let Some(&reason) = reads_and_writes.constant_errors_per_scope[index].first() {
            if innermost_error_constant_action.is_none() {
                innermost_error_constant_action = Some(RefactorAction {
                    description: constant_description,
                    kind: EXTRACT_CONSTANT_KIND,
                    disabled_reason: Some(reason.to_string()),
                    ..Default::default()
                });
            }
        } else if !constant_actions.iter().any(|action| action.description == constant_description)
            && let Some((edit, rename_position)) = extraction.extract_constant(&mut type_checker)
        {
            constant_actions.push(RefactorAction {
                description: constant_description,
                kind: EXTRACT_CONSTANT_KIND,
                edit,
                disabled_reason: None,
                rename_position,
            });
        }
    }

    let mut actions = Vec::new();
    if function_actions.is_empty() {
        actions.extend(innermost_error_function_action);
    } else {
        actions.append(&mut function_actions);
    }
    if constant_actions.is_empty() {
        actions.extend(innermost_error_constant_action);
    } else {
        actions.append(&mut constant_actions);
    }
    Ok(actions)
}

fn find_first_non_jsx_whitespace_token(
    source_file: P<SourceFile>,
    position: u32,
) -> Option<P<Node>> {
    let mut token = astnav::get_token_at_position(source_file, position);
    while ast::is_jsx_text(token) && token.as_jsx_text().contains_only_trivia_white_spaces {
        token = astnav::find_next_token(token, token.parent()?, source_file)?;
    }
    Some(token)
}

fn find_token_on_left_of_position(source_file: P<SourceFile>, position: u32) -> Option<P<Node>> {
    let token = astnav::get_token_at_position(source_file, position);
    if ast::is_token_kind(token.kind())
        && position > astnav::get_start_of_node(token, source_file, false)
        && position < end(token)
    {
        return Some(token);
    }
    astnav::find_preceding_token(source_file, position)
}

fn get_parent_node_in_span(
    node: Option<P<Node>>,
    source_file: P<SourceFile>,
    span_start: u32,
    span_end: u32,
) -> Option<P<Node>> {
    let mut node = node?;
    while let Some(parent) = node.parent() {
        let parent_start = astnav::get_start_of_node(parent, source_file, false);
        if ast::is_source_file(parent)
            || !(parent_start >= span_start && parent_start < span_end && end(parent) <= span_end)
        {
            return Some(node);
        }
        node = parent;
    }
    None
}

fn get_extractable_parent(node: Option<P<Node>>) -> Option<P<Node>> {
    ast::find_ancestor(node, |node| {
        node.parent().is_some_and(|parent| {
            is_extractable_expression(node) && !ast::is_binary_expression(parent)
        })
    })
}

fn is_extractable_expression(node: P<Node>) -> bool {
    let Some(parent) = node.parent() else {
        return false;
    };
    if parent.kind() == Kind::EnumMember {
        return false;
    }
    match node.kind() {
        Kind::StringLiteral => {
            !matches!(parent.kind(), Kind::ImportDeclaration | Kind::ImportSpecifier)
        }
        Kind::SpreadElement | Kind::ObjectBindingPattern | Kind::BindingElement => false,
        Kind::Identifier => !matches!(
            parent.kind(),
            Kind::BindingElement | Kind::ImportSpecifier | Kind::ExportSpecifier
        ),
        _ => true,
    }
}

fn is_string_literal_jsx_attribute(node: P<Node>) -> bool {
    ast::is_string_literal(node) && node.parent().is_some_and(ast::is_jsx_attribute)
}

fn is_in_jsx_content(node: P<Node>) -> bool {
    is_string_literal_jsx_attribute(node)
        || (matches!(
            node.kind(),
            Kind::JsxElement | Kind::JsxSelfClosingElement | Kind::JsxFragment
        ) && node
            .parent()
            .is_some_and(|parent| matches!(parent.kind(), Kind::JsxElement | Kind::JsxFragment)))
}

fn is_block_like(node: P<Node>) -> bool {
    matches!(
        node.kind(),
        Kind::Block | Kind::SourceFile | Kind::ModuleBlock | Kind::CaseClause | Kind::DefaultClause
    )
}

fn get_range_to_extract(
    source_file: P<SourceFile>,
    span_start: u32,
    span_end: u32,
    invoked: bool,
) -> Result<TargetRange, &'static str> {
    let length = span_end - span_start;
    if length == 0 && !invoked {
        return Err(CANNOT_EXTRACT_EMPTY);
    }
    let cursor_request = length == 0 && invoked;

    let start_token = find_first_non_jsx_whitespace_token(source_file, span_start);
    let end_token = find_token_on_left_of_position(source_file, span_end);
    let (adjusted_start, adjusted_end) = match (start_token, end_token) {
        (Some(start_token), Some(end_token)) if invoked => {
            let mut adjusted_end = end(end_token);
            if source_file.text().as_bytes().get(adjusted_end as usize) == Some(&b';') {
                adjusted_end += 1;
            }
            (astnav::get_start_of_node(start_token, source_file, false), adjusted_end)
        }
        _ => (span_start, span_end),
    };

    let start = if cursor_request {
        get_extractable_parent(start_token)
    } else {
        get_parent_node_in_span(start_token, source_file, adjusted_start, adjusted_end)
    };
    let end_node = if cursor_request {
        start
    } else {
        get_parent_node_in_span(end_token, source_file, adjusted_start, adjusted_end)
    };
    let (Some(start), Some(end_node)) = (start, end_node) else {
        return Err(CANNOT_EXTRACT_RANGE);
    };
    if start.flags().intersects(NodeFlags::JSDoc) {
        return Err(CANNOT_EXTRACT_JSDOC);
    }
    let Some(parent) = start.parent() else {
        return Err(CANNOT_EXTRACT_RANGE);
    };
    if end_node.parent() != Some(parent) {
        return Err(CANNOT_EXTRACT_RANGE);
    }

    let mut range_checker = RangeChecker {
        source_file,
        span_start,
        span_end,
        facts: 0,
        this_node: None,
        error: None,
        permitted_jumps: PERMIT_RETURN,
        seen_labels: Vec::new(),
    };

    if start != end_node {
        if !is_block_like(parent) {
            return Err(CANNOT_EXTRACT_RANGE);
        }
        let mut statements = Vec::new();
        for &statement in parent.statements() {
            if statement == start || !statements.is_empty() {
                range_checker.check_node(statement)?;
                statements.push(statement);
            }
            if statement == end_node {
                break;
            }
        }
        if statements.is_empty() {
            return Err(CANNOT_EXTRACT_RANGE);
        }
        return Ok(TargetRange {
            range: Range::Statements(statements),
            facts: range_checker.facts,
            this_node: range_checker.this_node,
        });
    }

    if ast::is_return_statement(start) && start.expression().is_none() {
        return Err(CANNOT_EXTRACT_RANGE);
    }

    let node = refine_node(start);
    let root = if ast::is_expression_statement(node) { node.expression() } else { Some(node) };
    if root.is_some_and(ast::is_identifier) {
        return Err(CANNOT_EXTRACT_IDENTIFIER);
    }
    range_checker.check_node(node)?;
    let range = if ast::is_statement(node) {
        Range::Statements(vec![node])
    } else if ast::is_expression_node(node) {
        match node.parent() {
            Some(parent) if ast::is_expression_statement(parent) => Range::Statements(vec![parent]),
            _ => Range::Expression(node),
        }
    } else if is_string_literal_jsx_attribute(node) {
        Range::Expression(node)
    } else {
        return Err(CANNOT_EXTRACT_RANGE);
    };
    Ok(TargetRange { range, facts: range_checker.facts, this_node: range_checker.this_node })
}

fn refine_node(node: P<Node>) -> P<Node> {
    if ast::is_return_statement(node) {
        if let Some(expression) = node.expression() {
            return expression;
        }
    } else if ast::is_variable_statement(node) || ast::is_variable_declaration_list(node) {
        let list = if ast::is_variable_statement(node) {
            node.as_variable_statement().declaration_list
        } else {
            node
        };
        let mut initializers = list
            .as_variable_declaration_list()
            .declarations
            .nodes()
            .iter()
            .filter_map(|declaration| declaration.initializer());
        if let (Some(initializer), None) = (initializers.next(), initializers.next()) {
            return initializer;
        }
    } else if ast::is_variable_declaration(node)
        && let Some(initializer) = node.initializer()
    {
        return initializer;
    }
    node
}

struct RangeChecker {
    source_file: P<SourceFile>,
    span_start: u32,
    span_end: u32,
    facts: u8,
    this_node: Option<P<Node>>,
    error: Option<&'static str>,
    permitted_jumps: u8,
    seen_labels: Vec<&'static str>,
}

impl RangeChecker {
    fn check_node(&mut self, node_to_check: P<Node>) -> Result<(), &'static str> {
        let extractable = ast::is_statement(node_to_check)
            || (ast::is_expression_node(node_to_check) && is_extractable_expression(node_to_check))
            || is_string_literal_jsx_attribute(node_to_check);
        if !extractable {
            return Err(STATEMENT_OR_EXPRESSION_EXPECTED);
        }
        if node_to_check.flags().intersects(NodeFlags::Ambient) {
            return Err(CANNOT_EXTRACT_AMBIENT_BLOCK);
        }
        if let Some(containing_class) = ast::get_containing_class(node_to_check) {
            self.check_for_static_context(node_to_check, containing_class);
        }

        self.error = None;
        self.permitted_jumps = PERMIT_RETURN;
        self.seen_labels.clear();
        self.visit(node_to_check);

        if self.facts & USES_THIS != 0 {
            let container = ast::get_this_container(node_to_check, false, false);
            if container.kind() == Kind::FunctionDeclaration
                || (container.kind() == Kind::MethodDeclaration
                    && container
                        .parent()
                        .is_some_and(|parent| parent.kind() == Kind::ObjectLiteralExpression))
                || container.kind() == Kind::FunctionExpression
            {
                self.facts |= USES_THIS_IN_FUNCTION;
            }
        }
        match self.error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn check_for_static_context(&mut self, node_to_check: P<Node>, containing_class: P<Node>) {
        let mut current = node_to_check;
        while current != containing_class {
            match current.kind() {
                Kind::PropertyDeclaration => {
                    if ast::is_static(current) {
                        self.facts |= IN_STATIC_REGION;
                    }
                    break;
                }
                Kind::Parameter => {
                    if ast::get_containing_function(current)
                        .is_some_and(|function| function.kind() == Kind::Constructor)
                    {
                        self.facts |= IN_STATIC_REGION;
                    }
                    break;
                }
                Kind::MethodDeclaration if ast::is_static(current) => {
                    self.facts |= IN_STATIC_REGION;
                }
                _ => {}
            }
            let Some(parent) = current.parent() else {
                break;
            };
            current = parent;
        }
    }

    fn visit_children(&mut self, node: P<Node>) {
        node.for_each_child(&mut |child| self.visit(child));
    }

    fn visit(&mut self, node: P<Node>) -> bool {
        if self.error.is_some() {
            return true;
        }

        if ast::is_declaration(node) {
            let declaring_node = if node.kind() == Kind::VariableDeclaration {
                node.parent().and_then(|parent| parent.parent())
            } else {
                Some(node)
            };
            if declaring_node.is_some_and(|declaring_node| {
                ast::has_syntactic_modifier(declaring_node, ModifierFlags::Export)
            }) {
                self.error = Some(CANNOT_EXTRACT_EXPORTED_ENTITY);
                return true;
            }
        }

        match node.kind() {
            Kind::ImportDeclaration => {
                self.error = Some(CANNOT_EXTRACT_IMPORT);
                return true;
            }
            Kind::ExportAssignment => {
                self.error = Some(CANNOT_EXTRACT_EXPORTED_ENTITY);
                return true;
            }
            Kind::SuperKeyword => {
                if node.parent().is_some_and(|parent| parent.kind() == Kind::CallExpression) {
                    let containing_class = ast::get_containing_class(node);
                    if containing_class.is_none_or(|containing_class| {
                        pos(containing_class) < self.span_start
                            || end(containing_class) >= self.span_end
                    }) {
                        self.error = Some(CANNOT_EXTRACT_SUPER);
                        return true;
                    }
                } else {
                    self.facts |= USES_THIS;
                    self.this_node = Some(node);
                }
            }
            Kind::ArrowFunction => {
                if arrow_function_uses_this(node) {
                    self.facts |= USES_THIS;
                    self.this_node = Some(node);
                }
                return false;
            }
            Kind::ClassDeclaration | Kind::FunctionDeclaration => {
                if node.parent().is_some_and(ast::is_source_file)
                    && !ast::is_external_module(self.source_file)
                {
                    self.error = Some(FUNCTION_WILL_NOT_BE_VISIBLE_IN_THE_NEW_SCOPE);
                }
                return false;
            }
            Kind::ClassExpression
            | Kind::FunctionExpression
            | Kind::MethodDeclaration
            | Kind::Constructor
            | Kind::GetAccessor
            | Kind::SetAccessor => return false,
            _ => {}
        }

        let saved_permitted_jumps = self.permitted_jumps;
        match node.kind() {
            Kind::IfStatement => self.permitted_jumps &= !PERMIT_RETURN,
            Kind::TryStatement => self.permitted_jumps = 0,
            Kind::Block => {
                if node.parent().is_some_and(|parent| {
                    parent.kind() == Kind::TryStatement
                        && parent.as_try_statement().finally_block == Some(node)
                }) {
                    self.permitted_jumps = PERMIT_RETURN;
                }
            }
            Kind::DefaultClause | Kind::CaseClause => self.permitted_jumps |= PERMIT_BREAK,
            _ => {
                if ast::is_iteration_statement(node, false) {
                    self.permitted_jumps |= PERMIT_BREAK | PERMIT_CONTINUE;
                }
            }
        }

        match node.kind() {
            Kind::ThisType | Kind::ThisKeyword => {
                self.facts |= USES_THIS;
                self.this_node = Some(node);
            }
            Kind::LabeledStatement => {
                self.seen_labels.push(node.as_labeled_statement().label.text());
                self.visit_children(node);
                self.seen_labels.pop();
            }
            Kind::BreakStatement | Kind::ContinueStatement => {
                if let Some(label) = node.label() {
                    if !self.seen_labels.contains(&label.text()) {
                        self.error = Some(CANNOT_EXTRACT_RANGE_CONTAINING_LABELED_BREAK_OR_CONTINUE_STATEMENT_WITH_TARGET_OUTSIDE_OF_THE_RANGE);
                    }
                } else {
                    let needed = if node.kind() == Kind::BreakStatement {
                        PERMIT_BREAK
                    } else {
                        PERMIT_CONTINUE
                    };
                    if self.permitted_jumps & needed == 0 {
                        self.error = Some(
                            CANNOT_EXTRACT_RANGE_CONTAINING_CONDITIONAL_BREAK_OR_CONTINUE_STATEMENTS,
                        );
                    }
                }
            }
            Kind::AwaitExpression => self.facts |= IS_ASYNC_FUNCTION,
            Kind::YieldExpression => self.facts |= IS_GENERATOR,
            Kind::ReturnStatement => {
                if self.permitted_jumps & PERMIT_RETURN != 0 {
                    self.facts |= HAS_RETURN;
                } else {
                    self.error = Some(CANNOT_EXTRACT_RANGE_CONTAINING_CONDITIONAL_RETURN_STATEMENT);
                }
            }
            _ => self.visit_children(node),
        }

        self.permitted_jumps = saved_permitted_jumps;
        false
    }
}

fn arrow_function_uses_this(node: P<Node>) -> bool {
    let mut uses_this = false;
    node.for_each_child(&mut |child| {
        let opaque = ast::is_class_like(child)
            || (ast::is_function_like(child) && !ast::is_arrow_function(child));
        if crate::utilities::is_this(child) || (!opaque && arrow_function_uses_this(child)) {
            uses_this = true;
        }
        false
    });
    uses_this
}

fn is_scope(node: P<Node>) -> bool {
    if ast::is_arrow_function(node) {
        return node.body().is_some_and(ast::is_block);
    }
    ast::is_function_like_declaration(node)
        || ast::is_source_file(node)
        || ast::is_module_block(node)
        || ast::is_class_like(node)
}

fn collect_enclosing_scopes(range: &TargetRange) -> Vec<P<Node>> {
    let mut current = range.first();
    if range.has(USES_THIS)
        && !range.has(USES_THIS_IN_FUNCTION)
        && let Some(containing_class) = ast::get_containing_class(current)
    {
        return match ast::find_ancestor(current, ast::is_function_like_declaration) {
            Some(containing_function) => vec![containing_function, containing_class],
            None => vec![containing_class],
        };
    }

    let mut scopes = Vec::new();
    while let Some(mut parent) = current.parent() {
        if parent.kind() == Kind::Parameter
            && let Some(outer) = ast::find_ancestor(parent, ast::is_function_like_declaration)
                .and_then(|function| function.parent())
        {
            parent = outer;
        }
        current = parent;
        if is_scope(current) {
            scopes.push(current);
            if current.kind() == Kind::SourceFile {
                break;
            }
        }
    }
    scopes
}

fn get_descriptions(source_file: P<SourceFile>, scope: P<Node>, index: usize) -> (String, String) {
    let function_part = if ast::is_function_like_declaration(scope) {
        "inner function"
    } else if ast::is_class_like(scope) {
        "method"
    } else {
        "function"
    };
    let constant_part = if ast::is_class_like(scope) { "readonly field" } else { "constant" };
    let name_text = |scope: P<Node>| scope.name().map(|name| node_text(source_file, name));
    let special_scope = match scope.kind() {
        Kind::SourceFile => {
            Some(if ast::is_external_module(source_file) { "module" } else { "global" })
        }
        _ => None,
    };
    let scope_description = match scope.kind() {
        Kind::Constructor => "constructor".to_string(),
        Kind::FunctionExpression | Kind::FunctionDeclaration => match scope.name() {
            Some(name) => format!("function '{}'", name.text()),
            None => "anonymous function".to_string(),
        },
        Kind::ArrowFunction => "arrow function".to_string(),
        Kind::MethodDeclaration => format!("method '{}'", name_text(scope).unwrap_or_default()),
        Kind::GetAccessor => format!("'get {}'", name_text(scope).unwrap_or_default()),
        Kind::SetAccessor => format!("'set {}'", name_text(scope).unwrap_or_default()),
        Kind::ClassDeclaration => match scope.name() {
            Some(name) => format!("class '{}'", name.text()),
            None => "anonymous class declaration".to_string(),
        },
        Kind::ClassExpression => match scope.name() {
            Some(name) => format!("class expression '{}'", name.text()),
            None => "anonymous class expression".to_string(),
        },
        Kind::ModuleBlock => {
            format!("namespace '{}'", scope.parent().and_then(name_text).unwrap_or_default())
        }
        _ => String::new(),
    };
    let describe = |part: &str| match special_scope {
        Some(special_scope) => {
            diagnostics::EXTRACT_TO_0_IN_1_SCOPE.localize(&[&part, &special_scope])
        }
        None => diagnostics::EXTRACT_TO_0_IN_1.localize(&[&part, &scope_description]),
    };
    let function_description = describe(function_part);
    let constant_description = if index == 0 && !ast::is_class_like(scope) {
        diagnostics::EXTRACT_TO_0_IN_ENCLOSING_SCOPE.localize(&[&constant_part])
    } else {
        describe(constant_part)
    };
    (function_description, constant_description)
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Usage {
    Read = 1,
    Write = 2,
}

struct UsageEntry {
    usage: Usage,
    symbol: P<Symbol>,
    node: P<Node>,
}

#[derive(Clone)]
struct Substitution {
    path: Vec<&'static str>,
    is_type: bool,
}

#[derive(Default)]
struct ScopeUsages {
    usages: OrderedMap<&'static str, UsageEntry>,
    substitutions: FxHashMap<P<Node>, Substitution>,
    type_parameter_usages: Vec<P<checker::Type>>,
}

struct ReadsAndWrites {
    usages_per_scope: Vec<ScopeUsages>,
    function_errors_per_scope: Vec<Vec<&'static str>>,
    constant_errors_per_scope: Vec<Vec<&'static str>>,
    exposed_variable_declarations: Vec<P<Node>>,
}

struct UsageCollector<'a> {
    checker: &'a mut Checker,
    source_file: P<SourceFile>,
    target_range: &'a TargetRange,
    scopes: &'a [P<Node>],
    enclosing_start: u32,
    enclosing_end: u32,
    usages_per_scope: Vec<ScopeUsages>,
    substitutions_per_scope: Vec<FxHashMap<P<Symbol>, Substitution>>,
    function_errors_per_scope: Vec<Vec<&'static str>>,
    constant_errors_per_scope: Vec<Vec<&'static str>>,
    visible_declarations_in_extracted_range: Vec<P<Node>>,
    exposed_variable_declarations: Vec<P<Node>>,
    has_exposed_non_variable_declaration: bool,
    seen_usages: FxHashMap<P<Symbol>, Usage>,
    in_generic_context: bool,
    walker: checker::SymbolWalker,
}

fn has_type_parameters(node: P<Node>) -> bool {
    matches!(
        node.kind(),
        Kind::CallSignature
            | Kind::ConstructSignature
            | Kind::MethodSignature
            | Kind::IndexSignature
            | Kind::FunctionType
            | Kind::ConstructorType
            | Kind::FunctionDeclaration
            | Kind::MethodDeclaration
            | Kind::Constructor
            | Kind::GetAccessor
            | Kind::SetAccessor
            | Kind::FunctionExpression
            | Kind::ArrowFunction
            | Kind::ClassDeclaration
            | Kind::ClassExpression
            | Kind::InterfaceDeclaration
            | Kind::TypeAliasDeclaration
    ) && !node.type_parameters().is_empty()
}

fn collect_reads_and_writes(
    target_range: &TargetRange,
    scopes: &[P<Node>],
    source_file: P<SourceFile>,
    checker: &mut Checker,
) -> ReadsAndWrites {
    let expression = match &target_range.range {
        Range::Expression(expression) => Some(*expression),
        Range::Statements(statements) => match statements[..] {
            [statement] if ast::is_expression_statement(statement) => statement.expression(),
            _ => None,
        },
    };
    let expression_diagnostic = match expression {
        None => Some(EXPRESSION_EXPECTED),
        Some(expression) => checker
            .get_type_at_location(expression)
            .flags()
            .intersects(checker::TypeFlags::Void | checker::TypeFlags::Never)
            .then_some(USELESS_CONSTANT_TYPE),
    };

    let (enclosing_start, enclosing_end) = match &target_range.range {
        Range::Expression(expression) => (pos(*expression), end(*expression)),
        Range::Statements(_) => (
            astnav::get_start_of_node(target_range.first(), source_file, false),
            end(target_range.last()),
        ),
    };

    let mut collector = UsageCollector {
        checker,
        source_file,
        target_range,
        scopes,
        enclosing_start,
        enclosing_end,
        usages_per_scope: Vec::new(),
        substitutions_per_scope: Vec::new(),
        function_errors_per_scope: Vec::new(),
        constant_errors_per_scope: Vec::new(),
        visible_declarations_in_extracted_range: Vec::new(),
        exposed_variable_declarations: Vec::new(),
        has_exposed_non_variable_declaration: false,
        seen_usages: FxHashMap::default(),
        in_generic_context: ast::find_ancestor(target_range.first(), has_type_parameters).is_some(),
        walker: checker::SymbolWalker::default(),
    };
    for &scope in scopes {
        collector.usages_per_scope.push(ScopeUsages::default());
        collector.substitutions_per_scope.push(FxHashMap::default());
        collector.function_errors_per_scope.push(Vec::new());
        let mut constant_errors = Vec::new();
        constant_errors.extend(expression_diagnostic);
        if ast::is_arrow_function(scope) && !scope.body().is_some_and(ast::is_block) {
            constant_errors.push(CANNOT_EXTRACT_TO_EXPRESSION_ARROW_FUNCTION);
        }
        collector.constant_errors_per_scope.push(constant_errors);
    }

    match &target_range.range {
        Range::Expression(expression) => collector.collect_usages(*expression, Usage::Read),
        Range::Statements(statements) => {
            for &statement in statements {
                collector.collect_usages(statement, Usage::Read);
            }
        }
    }

    if collector.in_generic_context
        && let Range::Expression(expression) = target_range.range
        && !ast::is_jsx_attribute(expression)
        && let Some(contextual_type) =
            collector.checker.get_contextual_type_exported(expression, ContextFlags::None)
    {
        collector.checker.walk_type_exported(&mut collector.walker, contextual_type);
    }

    let all_type_parameter_usages = collector.walker.visited_type_parameters();
    if !all_type_parameter_usages.is_empty() {
        let mut seen_type_parameter_usages: Vec<P<checker::Type>> = Vec::new();
        let mut index = 0;
        let mut current = Some(target_range.first());
        while let Some(node) = current
            && index < scopes.len()
        {
            if node == scopes[index] {
                collector.usages_per_scope[index]
                    .type_parameter_usages
                    .clone_from(&seen_type_parameter_usages);
                index += 1;
            }
            if has_type_parameters(node) {
                for &declaration in node.type_parameters() {
                    let type_parameter = collector.checker.get_type_at_location(declaration);
                    if all_type_parameter_usages.contains(&type_parameter)
                        && !seen_type_parameter_usages.contains(&type_parameter)
                    {
                        seen_type_parameter_usages.push(type_parameter);
                    }
                }
            }
            current = node.parent();
        }
    }

    if !collector.visible_declarations_in_extracted_range.is_empty() {
        let containing_lexical_scope =
            if ast::is_function_like_declaration(scopes[0]) || ast::is_source_file(scopes[0]) {
                Some(scopes[0])
            } else {
                ast::get_enclosing_block_scope_container(scopes[0])
            };
        if let Some(containing_lexical_scope) = containing_lexical_scope {
            containing_lexical_scope.for_each_child(&mut |child| {
                collector.check_for_used_declarations(child);
                false
            });
        }
    }

    let is_expression_range = matches!(target_range.range, Range::Expression(_));
    for (index, &scope) in scopes.iter().enumerate() {
        if index > 0
            && (!collector.usages_per_scope[index].usages.is_empty()
                || !collector.usages_per_scope[index].type_parameter_usages.is_empty())
        {
            collector.constant_errors_per_scope[index]
                .push(CANNOT_ACCESS_VARIABLES_FROM_NESTED_SCOPES);
        }
        if target_range.has(USES_THIS_IN_FUNCTION) && ast::is_class_like(scope) {
            collector.function_errors_per_scope[index]
                .push(CANNOT_EXTRACT_FUNCTIONS_CONTAINING_THIS_TO_METHOD);
        }
        let mut has_write = false;
        let mut readonly_class_property_write = false;
        for entry in collector.usages_per_scope[index].usages.values() {
            if entry.usage == Usage::Write {
                has_write = true;
                if entry.symbol.flags().intersects(ast::SymbolFlags::ClassMember)
                    && entry.symbol.value_declaration().is_some_and(|declaration| {
                        ast::has_syntactic_modifier(declaration, ModifierFlags::Readonly)
                    })
                {
                    readonly_class_property_write = true;
                }
            }
        }
        let error = if has_write && is_expression_range {
            Some(CANNOT_WRITE_IN_EXPRESSION)
        } else if readonly_class_property_write && index > 0 {
            Some(CANNOT_EXTRACT_READONLY_PROPERTY_INITIALIZER_OUTSIDE_CONSTRUCTOR)
        } else if collector.has_exposed_non_variable_declaration {
            Some(CANNOT_EXTRACT_EXPORTED_ENTITY)
        } else {
            None
        };
        if let Some(error) = error {
            collector.function_errors_per_scope[index].push(error);
            collector.constant_errors_per_scope[index].push(error);
        }
    }

    ReadsAndWrites {
        usages_per_scope: collector.usages_per_scope,
        function_errors_per_scope: collector.function_errors_per_scope,
        constant_errors_per_scope: collector.constant_errors_per_scope,
        exposed_variable_declarations: collector.exposed_variable_declarations,
    }
}

impl UsageCollector<'_> {
    fn collect_children(&mut self, node: P<Node>) {
        node.for_each_child(&mut |child| {
            self.collect_usages(child, Usage::Read);
            false
        });
    }

    fn collect_usages(&mut self, node: P<Node>, value_usage: Usage) {
        if self.in_generic_context {
            let node_type = self.checker.get_type_at_location(node);
            self.checker.walk_type_exported(&mut self.walker, node_type);
        }

        if ast::is_declaration(node) && node.symbol().is_some() {
            self.visible_declarations_in_extracted_range.push(node);
        }

        if ast::is_assignment_expression(node, false) {
            let binary = node.as_binary_expression();
            self.collect_usages(binary.left, Usage::Write);
            self.collect_usages(binary.right.get(), Usage::Read);
        } else if node.kind() == Kind::PostfixUnaryExpression {
            self.collect_usages(node.as_postfix_unary_expression().operand, Usage::Write);
        } else if node.kind() == Kind::PrefixUnaryExpression
            && matches!(
                node.as_prefix_unary_expression().operator,
                Kind::PlusPlusToken | Kind::MinusMinusToken
            )
        {
            self.collect_usages(node.as_prefix_unary_expression().operand, Usage::Write);
        } else if ast::is_identifier(node) {
            let Some(parent) = node.parent() else {
                return;
            };
            if ast::is_qualified_name(parent) && node != parent.as_qualified_name().left {
                return;
            }
            if ast::is_property_access_expression(parent) && parent.expression() != Some(node) {
                return;
            }
            self.record_usage(node, value_usage, ast::is_part_of_type_node(node));
        } else {
            self.collect_children(node);
        }
    }

    fn record_usage(&mut self, identifier: P<Node>, usage: Usage, is_type_node: bool) {
        let Some(symbol) = self.record_usage_by_symbol(identifier, usage, is_type_node) else {
            return;
        };
        for index in 0..self.scopes.len() {
            if let Some(substitution) = self.substitutions_per_scope[index].get(&symbol) {
                self.usages_per_scope[index].substitutions.insert(identifier, substitution.clone());
            }
        }
    }

    fn record_usage_by_symbol(
        &mut self,
        identifier: P<Node>,
        usage: Usage,
        is_type_name: bool,
    ) -> Option<P<Symbol>> {
        let symbol = self.get_symbol_referenced_by_identifier(identifier)?;
        let last_usage = self.seen_usages.get(&symbol).copied();
        if last_usage.is_some_and(|last_usage| last_usage >= usage) {
            return Some(symbol);
        }
        self.seen_usages.insert(symbol, usage);
        if last_usage.is_some() {
            for per_scope in &mut self.usages_per_scope {
                if let Some(entry) = per_scope.usages.get_mut(identifier.text()) {
                    *entry = UsageEntry { usage, symbol, node: identifier };
                }
            }
            return Some(symbol);
        }
        let source_file = self.source_file;
        let declaration_in_file =
            symbol.declarations().iter().copied().find(|&declaration| {
                ast::get_source_file_of_node(declaration) == Some(source_file)
            })?;
        if self.enclosing_start
            <= astnav::get_start_of_node(declaration_in_file, source_file, false)
            && self.enclosing_end >= end(declaration_in_file)
        {
            return None;
        }
        if self.target_range.has(IS_GENERATOR) && usage == Usage::Write {
            for errors in
                self.function_errors_per_scope.iter_mut().chain(&mut self.constant_errors_per_scope)
            {
                errors.push(CANNOT_EXTRACT_RANGE_THAT_CONTAINS_WRITES_TO_REFERENCES_LOCATED_OUTSIDE_OF_THE_TARGET_RANGE_IN_GENERATORS);
            }
        }
        for index in 0..self.scopes.len() {
            let scope = self.scopes[index];
            let resolved_symbol =
                self.checker.resolve_name_exported(symbol.name(), scope, symbol.flags(), false);
            if resolved_symbol == Some(symbol) {
                continue;
            }
            if self.substitutions_per_scope[index].contains_key(&symbol) {
                continue;
            }
            let mut path = Vec::new();
            if try_replace_with_qualified_name_or_property_access(
                Some(symbol.export_symbol().unwrap_or(symbol)),
                scope,
                &mut path,
            ) {
                self.substitutions_per_scope[index]
                    .insert(symbol, Substitution { path, is_type: is_type_name });
            } else if is_type_name {
                if !symbol.flags().intersects(ast::SymbolFlags::TypeParameter) {
                    self.function_errors_per_scope[index]
                        .push(TYPE_WILL_NOT_BE_VISIBLE_IN_THE_NEW_SCOPE);
                    self.constant_errors_per_scope[index]
                        .push(TYPE_WILL_NOT_BE_VISIBLE_IN_THE_NEW_SCOPE);
                }
            } else {
                self.usages_per_scope[index]
                    .usages
                    .insert(identifier.text(), UsageEntry { usage, symbol, node: identifier });
            }
        }
        Some(symbol)
    }

    fn check_for_used_declarations(&mut self, node: P<Node>) {
        match &self.target_range.range {
            Range::Expression(expression) if *expression == node => return,
            Range::Statements(statements) if statements.contains(&node) => return,
            _ => {}
        }
        let symbol = if ast::is_identifier(node) {
            self.get_symbol_referenced_by_identifier(node)
        } else {
            self.checker.get_symbol_at_location_exported(node)
        };
        if let Some(symbol) = symbol
            && let Some(&declaration) = self
                .visible_declarations_in_extracted_range
                .iter()
                .find(|declaration| declaration.symbol() == Some(symbol))
        {
            if ast::is_variable_declaration(declaration) {
                if !self.exposed_variable_declarations.contains(&declaration) {
                    self.exposed_variable_declarations.push(declaration);
                }
            } else {
                self.has_exposed_non_variable_declaration = true;
            }
        }
        node.for_each_child(&mut |child| {
            self.check_for_used_declarations(child);
            false
        });
    }

    fn get_symbol_referenced_by_identifier(&mut self, identifier: P<Node>) -> Option<P<Symbol>> {
        match identifier.parent() {
            Some(parent)
                if ast::is_shorthand_property_assignment(parent)
                    && parent.name() == Some(identifier) =>
            {
                self.checker.get_shorthand_assignment_value_symbol(Some(parent))
            }
            _ => self.checker.get_symbol_at_location_exported(identifier),
        }
    }
}

fn try_replace_with_qualified_name_or_property_access(
    symbol: Option<P<Symbol>>,
    scope: P<Node>,
    path: &mut Vec<&'static str>,
) -> bool {
    let Some(symbol) = symbol else {
        return false;
    };
    if symbol.declarations().iter().any(|declaration| declaration.parent() == Some(scope)) {
        path.push(symbol.name());
        return true;
    }
    if !try_replace_with_qualified_name_or_property_access(symbol.parent(), scope, path) {
        return false;
    }
    path.push(symbol.name());
    true
}

fn new_substitution(factory: &NodeFactory, substitution: &Substitution) -> P<Node> {
    let mut result = factory.new_identifier(substitution.path[0]);
    for &name in &substitution.path[1..] {
        let name = factory.new_identifier(name);
        result = if substitution.is_type {
            factory.new_qualified_name(result, name)
        } else {
            factory.new_property_access_expression(result, None, name, NodeFlags::None)
        };
    }
    result
}

fn get_unique_name(base_name: &str, source_file: P<SourceFile>) -> String {
    let mut name = base_name.to_string();
    let mut index = 1;
    while source_file.has_identifier(&name) {
        name = format!("{base_name}_{index}");
        index += 1;
    }
    name
}

fn get_statements_or_class_elements(scope: P<Node>) -> &'static [P<Node>] {
    if ast::is_function_like_declaration(scope) {
        match scope.body() {
            Some(body) if ast::is_block(body) => body.statements(),
            _ => &[],
        }
    } else if ast::is_class_like(scope) {
        scope.members()
    } else {
        scope.statements()
    }
}

fn index_in_text_change(change: &str, name: &str) -> Option<usize> {
    if change.starts_with(name) {
        return Some(0);
    }
    change
        .find(&format!(" {name}"))
        .or_else(|| change.find(&format!(".{name}")))
        .or_else(|| change.find(&format!("\"{name}")))
        .map(|index| index + 1)
}

struct Extraction<'a> {
    context: &'a Context,
    refactor_context: &'a RefactorContext<'a>,
    target_range: &'a TargetRange,
    scope: P<Node>,
    usages: &'a ScopeUsages,
}

type ExtractionEdit = (lsproto::WorkspaceEdit, Option<lsproto::Position>);

impl Extraction<'_> {
    fn new_tracker(&self) -> change::Tracker {
        change::new_tracker(
            self.context,
            &self.refactor_context.program.options(),
            self.refactor_context.ls.format_options(),
            Arc::clone(&self.refactor_context.ls.converters),
        )
    }

    fn type_to_type_node(
        &self,
        type_checker: &mut Checker,
        node_builder: P<NodeBuilder>,
        t: P<checker::Type>,
    ) -> Option<P<Node>> {
        node_builder.type_to_type_node(
            type_checker,
            t,
            Some(self.scope),
            Flags::NoTruncation,
            InternalFlags::AllowUnresolvedNames,
            None,
        )
    }

    fn finish(
        &self,
        mut change_tracker: change::Tracker,
        name: &str,
        prefer_last_location: bool,
    ) -> Option<ExtractionEdit> {
        let source_file = self.refactor_context.source_file;
        let (mut changes, unmappable) = change_tracker.get_changes();
        if !unmappable.is_empty() {
            return None;
        }
        let edits =
            changes.shift_remove(crate::lsconv::Script::original_file_name(&source_file))?;
        if edits.is_empty() {
            return None;
        }
        let ls = self.refactor_context.ls;
        let mut delta: isize = 0;
        let mut rename_location = None;
        for edit in &edits {
            let start = ls.converters.line_and_character_to_position(&source_file, edit.range.start)
                as isize;
            let edit_end =
                ls.converters.line_and_character_to_position(&source_file, edit.range.end) as isize;
            if let Some(index) = index_in_text_change(&edit.new_text, name) {
                rename_location = usize::try_from(start + delta).ok().map(|start| start + index);
                if !prefer_last_location {
                    break;
                }
            }
            delta += isize::try_from(edit.new_text.len()).ok()? - (edit_end - start);
        }
        let rename_position = rename_location
            .map(|location| rename_position_after_edits(ls, source_file, &edits, location));
        let mut lsp_changes = OrderedMap::default();
        lsp_changes.insert(self.refactor_context.uri.clone(), edits);
        Some((
            lsproto::WorkspaceEdit { changes: Some(lsp_changes), ..Default::default() },
            rename_position,
        ))
    }

    fn scope_name(&self) -> Option<&'static str> {
        self.scope.name().map(|name| node_text(self.refactor_context.source_file, name))
    }

    fn extract_function(
        &self,
        type_checker: &mut Checker,
        exposed_variable_declarations: &[P<Node>],
    ) -> Option<ExtractionEdit> {
        let source_file = self.refactor_context.source_file;
        let range = self.target_range;
        let scope = self.scope;
        let mut change_tracker = self.new_tracker();
        let factory = change_tracker.node_factory.clone();
        let node_builder =
            checker::new_node_builder_ex(type_checker, change_tracker.emit_context, None);

        let scope_is_class = ast::is_class_like(scope);
        let function_name_text =
            get_unique_name(if scope_is_class { "newMethod" } else { "newFunction" }, source_file);
        let function_name_text = factory.alloc_text(&function_name_text);

        let mut parameters = Vec::new();
        let mut call_arguments = Vec::new();
        let mut writes: Vec<&'static str> = Vec::new();
        for (&name, usage) in &self.usages.usages {
            let type_node = type_checker
                .get_type_of_symbol_at_location(usage.symbol, Some(usage.node))
                .and_then(|t| {
                    let t = type_checker.get_base_type_of_literal_type_exported(t);
                    self.type_to_type_node(type_checker, node_builder, t)
                });
            parameters.push(factory.new_parameter_declaration(
                None,
                None,
                factory.new_identifier(name),
                None,
                type_node,
                None,
            ));
            if usage.usage == Usage::Write {
                writes.push(usage.symbol.name());
            }
            call_arguments.push(factory.new_identifier(name));
        }

        let span_start = self.refactor_context.span.source_pos()?;
        let mut type_parameter_declarations: Vec<P<Node>> = self
            .usages
            .type_parameter_usages
            .iter()
            .filter_map(|type_parameter| {
                type_parameter
                    .symbol()?
                    .declarations()
                    .iter()
                    .copied()
                    .filter(|&declaration| pos(declaration) < span_start)
                    .min_by_key(|&declaration| pos(declaration))
            })
            .collect();
        type_parameter_declarations.sort_by_key(|&declaration| pos(declaration));
        let mut type_parameters = None;
        let mut call_type_arguments = None;
        if !self.usages.type_parameter_usages.is_empty() {
            let mut declarations = Vec::new();
            let mut arguments = Vec::new();
            for &declaration in &type_parameter_declarations {
                declarations.push(factory.deep_clone_node(Some(declaration))?);
                arguments.push(factory.new_type_reference_node(
                    factory.new_identifier(declaration.name()?.text()),
                    None,
                ));
            }
            type_parameters = Some(factory.new_node_list(declarations));
            call_type_arguments = Some(factory.new_node_list(arguments));
        }

        let mut return_type = None;
        if let Range::Expression(expression) = range.range
            && let Some(contextual_type) =
                type_checker.get_contextual_type_exported(expression, ContextFlags::None)
        {
            return_type = self.type_to_type_node(type_checker, node_builder, contextual_type);
        }

        let mut assignment_names: Vec<&'static str> = Vec::new();
        for declaration in exposed_variable_declarations {
            assignment_names.push(declaration.symbol()?.name());
        }
        assignment_names.extend(&writes);
        let (body, has_return_value_property) = transform_function_body(
            &factory,
            &range.range,
            &assignment_names,
            &self.usages.substitutions,
            range.has(HAS_RETURN),
        );

        suppress_leading_and_trailing_trivia(change_tracker.emit_context, body);

        let call_this = range.has(USES_THIS_IN_FUNCTION);
        let in_static_region = range.has(IN_STATIC_REGION);
        let asterisk_token =
            range.has(IS_GENERATOR).then(|| factory.new_token(Kind::AsteriskToken));
        let new_function = if scope_is_class {
            let mut modifiers = vec![factory.new_modifier(Kind::PrivateKeyword)];
            if in_static_region {
                modifiers.push(factory.new_modifier(Kind::StaticKeyword));
            }
            if range.has(IS_ASYNC_FUNCTION) {
                modifiers.push(factory.new_modifier(Kind::AsyncKeyword));
            }
            factory.new_method_declaration(
                Some(factory.new_modifier_list(modifiers)),
                asterisk_token,
                factory.new_identifier(function_name_text),
                None,
                type_parameters,
                Some(factory.new_node_list(parameters)),
                return_type,
                None,
                Some(body),
            )
        } else {
            if call_this {
                let this_type = type_checker.get_type_at_location(range.this_node?);
                parameters.insert(
                    0,
                    factory.new_parameter_declaration(
                        None,
                        None,
                        factory.new_identifier("this"),
                        None,
                        self.type_to_type_node(type_checker, node_builder, this_type),
                        None,
                    ),
                );
            }
            factory.new_function_declaration(
                range.has(IS_ASYNC_FUNCTION).then(|| {
                    factory.new_modifier_list(vec![factory.new_modifier(Kind::AsyncKeyword)])
                }),
                asterisk_token,
                Some(factory.new_identifier(function_name_text)),
                type_parameters,
                Some(factory.new_node_list(parameters)),
                return_type,
                None,
                Some(body),
            )
        };

        let min_insertion_pos = end(range.last());
        let node_to_insert_before =
            get_statements_or_class_elements(scope).iter().copied().find(|&child| {
                pos(child) >= min_insertion_pos
                    && ast::is_function_like_declaration(child)
                    && child.kind() != Kind::Constructor
            });
        if let Some(node_to_insert_before) = node_to_insert_before {
            change_tracker.insert_node_before(
                source_file,
                node_to_insert_before,
                new_function,
                true,
                LeadingTriviaOption::None,
            );
        } else {
            insert_node_at_end_of_scope(&mut change_tracker, source_file, scope, new_function)?;
        }

        let function_reference = factory.new_identifier(function_name_text);
        let called = if scope_is_class {
            let left = if in_static_region {
                factory.new_identifier(self.scope_name()?)
            } else {
                factory.new_keyword_expression(Kind::ThisKeyword)
            };
            factory.new_property_access_expression(left, None, function_reference, NodeFlags::None)
        } else {
            function_reference
        };
        let called = if call_this {
            call_arguments.insert(0, factory.new_keyword_expression(Kind::ThisKeyword));
            factory.new_property_access_expression(
                called,
                None,
                factory.new_identifier("call"),
                NodeFlags::None,
            )
        } else {
            called
        };
        let mut call = factory.new_call_expression(
            called,
            None,
            call_type_arguments,
            factory.new_node_list(call_arguments),
            NodeFlags::None,
        );
        if range.has(IS_GENERATOR) {
            call = factory
                .new_yield_expression(Some(factory.new_token(Kind::AsteriskToken)), Some(call));
        }
        if range.has(IS_ASYNC_FUNCTION) {
            call = factory.new_await_expression(call);
        }
        if let Range::Expression(expression) = range.range
            && is_in_jsx_content(expression)
        {
            call = factory.new_jsx_expression(None, Some(call));
        }

        let shorthand = |name: &'static str| {
            factory.new_shorthand_property_assignment(
                None,
                factory.new_identifier(name),
                None,
                None,
                None,
                None,
            )
        };
        let assign = |left: P<Node>, right: P<Node>| {
            factory.new_expression_statement(factory.new_binary_expression(
                None,
                left,
                None,
                factory.new_token(Kind::EqualsToken),
                right,
            ))
        };
        let declare = |name: P<Node>, type_node: Option<P<Node>>, initializer, flags| {
            factory.new_variable_statement(
                None,
                factory.new_variable_declaration_list(
                    factory.new_node_list(vec![factory.new_variable_declaration(
                        name,
                        None,
                        type_node,
                        initializer,
                    )]),
                    flags,
                ),
            )
        };
        let list_flags = |declaration: P<Node>| {
            declaration.parent().map_or(NodeFlags::None, |list| {
                list.flags() & (NodeFlags::Let | NodeFlags::Const | NodeFlags::Using)
            })
        };

        let mut new_nodes = Vec::new();
        if !exposed_variable_declarations.is_empty() && writes.is_empty() {
            if has_return_value_property || range.has(HAS_RETURN) {
                return None;
            }
            if let [declaration] = exposed_variable_declarations[..] {
                new_nodes.push(declare(
                    factory.deep_clone_node(declaration.name())?,
                    factory.deep_clone_node(declaration.type_node()),
                    Some(call),
                    list_flags(declaration),
                ));
            } else {
                let mut binding_elements = Vec::new();
                let mut type_elements = Vec::new();
                let mut common_flags = list_flags(exposed_variable_declarations[0]);
                let mut saw_explicit_type = false;
                for &declaration in exposed_variable_declarations {
                    binding_elements.push(factory.new_binding_element(
                        None,
                        None,
                        factory.deep_clone_node(declaration.name()),
                        None,
                    ));
                    let variable_type = type_checker.get_type_at_location(declaration);
                    let variable_type =
                        type_checker.get_base_type_of_literal_type_exported(variable_type);
                    type_elements.push(factory.new_property_signature_declaration(
                        None,
                        factory.new_identifier(declaration.symbol()?.name()),
                        None,
                        self.type_to_type_node(type_checker, node_builder, variable_type),
                        None,
                    ));
                    saw_explicit_type = saw_explicit_type || declaration.type_node().is_some();
                    common_flags &= list_flags(declaration);
                }
                let type_literal = saw_explicit_type.then(|| {
                    let type_literal =
                        factory.new_type_literal_node(factory.new_node_list(type_elements));
                    change_tracker.emit_context.set_emit_flags(type_literal, EmitFlags::SingleLine);
                    type_literal
                });
                new_nodes.push(declare(
                    factory.new_binding_pattern(
                        Kind::ObjectBindingPattern,
                        factory.new_node_list(binding_elements),
                    ),
                    type_literal,
                    Some(call),
                    common_flags,
                ));
            }
        } else if !exposed_variable_declarations.is_empty() || !writes.is_empty() {
            for &declaration in exposed_variable_declarations {
                let mut flags = list_flags(declaration);
                if flags.intersects(NodeFlags::Const) {
                    flags = (flags & !NodeFlags::Const) | NodeFlags::Let;
                }
                new_nodes.push(declare(
                    factory.new_identifier(declaration.symbol()?.name()),
                    get_type_deep_clone_union_undefined(&factory, declaration.type_node()),
                    None,
                    flags,
                ));
            }
            if has_return_value_property {
                new_nodes.push(declare(
                    factory.new_identifier("__return"),
                    get_type_deep_clone_union_undefined(&factory, return_type),
                    None,
                    NodeFlags::Let,
                ));
            }
            if let [name] = assignment_names[..]
                && !has_return_value_property
            {
                new_nodes.push(assign(factory.new_identifier(name), call));
                if range.has(HAS_RETURN) {
                    new_nodes.push(factory.new_return_statement(None));
                }
            } else {
                let mut assignments = Vec::new();
                if has_return_value_property {
                    assignments.push(shorthand("__return"));
                }
                assignments.extend(assignment_names.iter().map(|&name| shorthand(name)));
                new_nodes.push(assign(
                    factory
                        .new_object_literal_expression(factory.new_node_list(assignments), false),
                    call,
                ));
                if has_return_value_property {
                    new_nodes.push(
                        factory.new_return_statement(Some(factory.new_identifier("__return"))),
                    );
                }
            }
        } else if range.has(HAS_RETURN) {
            new_nodes.push(factory.new_return_statement(Some(call)));
        } else if matches!(range.range, Range::Statements(_)) {
            new_nodes.push(factory.new_expression_statement(call));
        } else {
            new_nodes.push(call);
        }

        match &range.range {
            Range::Statements(_) => change_tracker.replace_node_range_with_nodes(
                source_file,
                range.first(),
                range.last(),
                new_nodes,
            ),
            Range::Expression(expression) => {
                change_tracker.replace_node_with_nodes(source_file, *expression, new_nodes, None);
            }
        }

        self.finish(change_tracker, function_name_text, false)
    }

    fn extract_constant(&self, type_checker: &mut Checker) -> Option<ExtractionEdit> {
        let source_file = self.refactor_context.source_file;
        let scope = self.scope;
        let node = match &self.target_range.range {
            Range::Expression(expression) => *expression,
            Range::Statements(statements) => statements[0].expression()?,
        };
        let parent = node.parent()?;
        let mut change_tracker = self.new_tracker();
        let factory = change_tracker.node_factory.clone();
        let node_builder =
            checker::new_node_builder_ex(type_checker, change_tracker.emit_context, None);
        let scope_is_class = ast::is_class_like(scope);

        let local_name_text = if ast::is_property_access_expression(node)
            && !scope_is_class
            && let Some(name) = node.name()
            && !ast::is_private_identifier(name)
            && scanner::identifier_to_keyword_kind(name) == Kind::Unknown
            && type_checker
                .resolve_name_exported(name.text(), node, ast::SymbolFlags::Value, false)
                .is_none()
        {
            name.text()
        } else {
            factory.alloc_text(&get_unique_name(
                if scope_is_class { "newProperty" } else { "newLocal" },
                source_file,
            ))
        };

        let mut variable_type = None;
        if type_checker.is_context_sensitive_exported(node)
            && let Some(contextual_type) =
                type_checker.get_contextual_type_exported(node, ContextFlags::None)
        {
            variable_type = self.type_to_type_node(type_checker, node_builder, contextual_type);
        }

        let mut initializer = ast::skip_parentheses(node);
        if !self.usages.substitutions.is_empty() {
            let mut visitor = new_substituting_visitor(&factory, &self.usages.substitutions, None);
            initializer = visitor.visit_node(Some(initializer))?;
        }
        if let Some(transformed) = self.transform_function_initializer_and_type(
            type_checker,
            node_builder,
            &factory,
            node,
            variable_type,
            initializer,
        ) {
            variable_type = None;
            initializer = transformed;
        }

        suppress_leading_and_trailing_trivia(change_tracker.emit_context, initializer);

        let in_static_region = self.target_range.has(IN_STATIC_REGION);
        let wrap_reference = |reference: P<Node>| {
            if is_in_jsx_content(node) {
                factory.new_jsx_expression(None, Some(reference))
            } else {
                reference
            }
        };
        if scope_is_class {
            let mut modifiers = vec![factory.new_modifier(Kind::PrivateKeyword)];
            if in_static_region {
                modifiers.push(factory.new_modifier(Kind::StaticKeyword));
            }
            modifiers.push(factory.new_modifier(Kind::ReadonlyKeyword));
            let new_variable = factory.new_property_declaration(
                Some(factory.new_modifier_list(modifiers)),
                factory.new_identifier(local_name_text),
                None,
                variable_type,
                Some(initializer),
            );
            let left = if in_static_region {
                factory.new_identifier(self.scope_name()?)
            } else {
                factory.new_keyword_expression(Kind::ThisKeyword)
            };
            let local_reference = wrap_reference(factory.new_property_access_expression(
                left,
                None,
                factory.new_identifier(local_name_text),
                NodeFlags::None,
            ));
            let node_to_insert_before = get_node_to_insert_property_before(pos(node), scope)?;
            change_tracker.insert_node_before(
                source_file,
                node_to_insert_before,
                new_variable,
                true,
                LeadingTriviaOption::None,
            );
            change_tracker.replace_node(source_file, node, local_reference, None);
        } else {
            let new_variable_declaration = factory.new_variable_declaration(
                factory.new_identifier(local_name_text),
                None,
                variable_type,
                Some(initializer),
            );
            let new_variable_statement = |declaration: P<Node>| {
                factory.new_variable_statement(
                    None,
                    factory.new_variable_declaration_list(
                        factory.new_node_list(vec![declaration]),
                        NodeFlags::Const,
                    ),
                )
            };
            if let Some(old_variable_declaration) =
                get_containing_variable_declaration_if_in_list(node, scope)
            {
                change_tracker.insert_node_before(
                    source_file,
                    old_variable_declaration,
                    new_variable_declaration,
                    false,
                    LeadingTriviaOption::None,
                );
                change_tracker.replace_node(
                    source_file,
                    node,
                    factory.new_identifier(local_name_text),
                    None,
                );
            } else if parent.kind() == Kind::ExpressionStatement
                && Some(scope) == ast::find_ancestor(node, is_scope)
            {
                change_tracker.replace_node(
                    source_file,
                    parent,
                    new_variable_statement(new_variable_declaration),
                    None,
                );
            } else {
                let statement = new_variable_statement(new_variable_declaration);
                let node_to_insert_before = get_node_to_insert_constant_before(node, scope)?;
                if pos(node_to_insert_before) == 0 {
                    change_tracker.insert_at_top_of_file(source_file, &[statement], false);
                } else {
                    change_tracker.insert_node_before(
                        source_file,
                        node_to_insert_before,
                        statement,
                        false,
                        LeadingTriviaOption::None,
                    );
                }
                if parent.kind() == Kind::ExpressionStatement {
                    change_tracker.delete(source_file, parent);
                } else {
                    change_tracker.replace_node(
                        source_file,
                        node,
                        wrap_reference(factory.new_identifier(local_name_text)),
                        None,
                    );
                }
            }
        }

        self.finish(change_tracker, local_name_text, true)
    }

    fn transform_function_initializer_and_type(
        &self,
        type_checker: &mut Checker,
        node_builder: P<NodeBuilder>,
        factory: &NodeFactory,
        node: P<Node>,
        variable_type: Option<P<Node>>,
        initializer: P<Node>,
    ) -> Option<P<Node>> {
        variable_type?;
        if !(ast::is_function_expression(initializer) || ast::is_arrow_function(initializer))
            || !initializer.type_parameters().is_empty()
        {
            return None;
        }
        let function_type = type_checker.get_type_at_location(node);
        let &[function_signature] = type_checker
            .get_signatures_of_type_exported(function_type, checker::SignatureKind::Call)
        else {
            return None;
        };
        if !function_signature.type_parameters().is_empty() {
            return None;
        }

        let any_type = type_checker.get_any_type();
        let mut parameters = Vec::new();
        for &parameter in initializer.parameters() {
            if parameter.type_node().is_some() {
                parameters.push(parameter);
                continue;
            }
            let parameter_type = type_checker.get_type_at_location(parameter);
            if parameter_type == any_type {
                return None;
            }
            let declaration = parameter.as_parameter_declaration();
            parameters.push(factory.update_parameter_declaration(
                parameter,
                parameter.modifiers(),
                declaration.dot_dot_dot_token(),
                parameter.name()?,
                declaration.question_token(),
                self.type_to_type_node(type_checker, node_builder, parameter_type),
                parameter.initializer(),
            ));
        }
        let return_type = if let Some(return_type) = initializer.type_node() {
            Some(return_type)
        } else {
            let return_type =
                type_checker.get_return_type_of_signature_exported(function_signature);
            self.type_to_type_node(type_checker, node_builder, return_type)
        };
        if ast::is_arrow_function(initializer) {
            return Some(factory.update_arrow_function(
                initializer,
                initializer.modifiers(),
                None,
                Some(factory.new_node_list(parameters)),
                return_type,
                None,
                initializer.as_arrow_function().equals_greater_than_token,
                initializer.body(),
            ));
        }
        if let Some(this_parameter) = function_signature.this_parameter()
            && parameters
                .first()
                .is_none_or(|first| first.name().is_some_and(|name| name.text() != "this"))
            && let Some(this_type) =
                type_checker.get_type_of_symbol_at_location(this_parameter, Some(node))
        {
            parameters.insert(
                0,
                factory.new_parameter_declaration(
                    None,
                    None,
                    factory.new_identifier("this"),
                    None,
                    self.type_to_type_node(type_checker, node_builder, this_type),
                    None,
                ),
            );
        }
        Some(factory.update_function_expression(
            initializer,
            initializer.modifiers(),
            initializer.as_function_expression().asterisk_token(),
            initializer.name(),
            None,
            Some(factory.new_node_list(parameters)),
            return_type,
            None,
            initializer.body(),
        ))
    }
}

fn suppress_leading_and_trailing_trivia(emit_context: P<EmitContext>, node: P<Node>) {
    let mut current = Some(node);
    while let Some(node) = current {
        emit_context.add_emit_flags(node, EmitFlags::NoLeadingComments);
        current = None;
        node.for_each_child(&mut |child| {
            current = Some(child);
            true
        });
    }
    let mut current = Some(node);
    while let Some(node) = current {
        emit_context.add_emit_flags(node, EmitFlags::NoTrailingComments);
        current = None;
        node.for_each_child(&mut |child| {
            current = Some(child);
            false
        });
    }
}

fn get_type_deep_clone_union_undefined(
    factory: &NodeFactory,
    type_node: Option<P<Node>>,
) -> Option<P<Node>> {
    let clone = factory.deep_clone_node(type_node)?;
    let mut without_parens = clone;
    while without_parens.kind() == Kind::ParenthesizedType {
        without_parens = without_parens.as_parenthesized_type_node().type_;
    }
    if without_parens.kind() == Kind::UnionType
        && without_parens
            .as_union_type_node()
            .types()
            .nodes()
            .iter()
            .any(|t| t.kind() == Kind::UndefinedKeyword)
    {
        return Some(clone);
    }
    Some(factory.new_union_type_node(
        factory.new_node_list(vec![clone, factory.new_keyword_type_node(Kind::UndefinedKeyword)]),
    ))
}

struct ReturnRewrite {
    assignment_names: Vec<&'static str>,
    ignore_returns: Cell<bool>,
    has_return_value_property: Cell<bool>,
}

fn new_return_of_assignments(
    factory: &NodeFactory,
    names: &[&'static str],
    return_value: Option<P<Node>>,
) -> P<Node> {
    if return_value.is_none()
        && let [name] = names[..]
    {
        return factory.new_return_statement(Some(factory.new_identifier(name)));
    }
    let mut assignments = Vec::new();
    if let Some(return_value) = return_value {
        assignments.push(factory.new_property_assignment(
            None,
            factory.new_identifier("__return"),
            None,
            None,
            return_value,
        ));
    }
    assignments.extend(names.iter().map(|&name| {
        factory.new_shorthand_property_assignment(
            None,
            factory.new_identifier(name),
            None,
            None,
            None,
            None,
        )
    }));
    factory.new_return_statement(Some(
        factory.new_object_literal_expression(factory.new_node_list(assignments), false),
    ))
}

fn new_substituting_visitor(
    factory: &NodeFactory,
    substitutions: &FxHashMap<P<Node>, Substitution>,
    return_rewrite: Option<Rc<ReturnRewrite>>,
) -> ast::NodeVisitor {
    let substitutions = substitutions.clone();
    let visit: ast::VisitFn = Rc::new(move |visitor: &mut ast::NodeVisitor, node: P<Node>| {
        if let Some(rewrite) = &return_rewrite {
            if !rewrite.ignore_returns.get() && ast::is_return_statement(node) {
                let return_value = match node.expression() {
                    Some(expression) => {
                        rewrite.has_return_value_property.set(true);
                        visitor.visit_node(Some(expression))
                    }
                    None => None,
                };
                return Some(new_return_of_assignments(
                    &visitor.factory,
                    &rewrite.assignment_names,
                    return_value,
                ));
            }
            let old_ignore_returns = rewrite.ignore_returns.get();
            rewrite.ignore_returns.set(
                old_ignore_returns
                    || ast::is_function_like_declaration(node)
                    || ast::is_class_like(node),
            );
            let result = match substitutions.get(&node) {
                Some(substitution) => Some(new_substitution(&visitor.factory, substitution)),
                None => visitor.visit_each_child(Some(node)),
            };
            rewrite.ignore_returns.set(old_ignore_returns);
            return result;
        }
        match substitutions.get(&node) {
            Some(substitution) => Some(new_substitution(&visitor.factory, substitution)),
            None => visitor.visit_each_child(Some(node)),
        }
    });
    ast::new_node_visitor(Some(visit), Some(factory.clone()), ast::NodeVisitorHooks::default())
}

fn transform_function_body(
    factory: &NodeFactory,
    range: &Range,
    assignment_names: &[&'static str],
    substitutions: &FxHashMap<P<Node>, Substitution>,
    has_return: bool,
) -> (P<Node>, bool) {
    let has_writes_or_variable_declarations = !assignment_names.is_empty();
    let statements = match range {
        Range::Statements(statements) => statements.clone(),
        Range::Expression(expression) => {
            vec![factory.new_return_statement(Some(ast::skip_parentheses(*expression)))]
        }
    };
    if !has_writes_or_variable_declarations && substitutions.is_empty() {
        return (factory.new_block(factory.new_node_list(statements), true), false);
    }
    let rewrite = Rc::new(ReturnRewrite {
        assignment_names: assignment_names.to_vec(),
        ignore_returns: Cell::new(false),
        has_return_value_property: Cell::new(false),
    });
    let mut visitor = new_substituting_visitor(
        factory,
        substitutions,
        has_writes_or_variable_declarations.then(|| Rc::clone(&rewrite)),
    );
    let mut rewritten_statements: Vec<P<Node>> =
        statements.iter().filter_map(|&statement| visitor.visit_node(Some(statement))).collect();
    if has_writes_or_variable_declarations && !has_return && matches!(range, Range::Statements(_)) {
        rewritten_statements.push(new_return_of_assignments(factory, assignment_names, None));
    }
    (
        factory.new_block(factory.new_node_list(rewritten_statements), true),
        rewrite.has_return_value_property.get(),
    )
}

fn insert_node_at_end_of_scope(
    change_tracker: &mut change::Tracker,
    source_file: P<SourceFile>,
    scope: P<Node>,
    new_node: P<Node>,
) -> Option<()> {
    let last_token = if ast::is_source_file(scope) {
        source_file.end_of_file_token
    } else {
        let container = if ast::is_class_like(scope) || ast::is_module_block(scope) {
            scope
        } else {
            scope.body()?
        };
        let close = end(container).checked_sub(1)?;
        if source_file.text().as_bytes().get(close as usize) != Some(&b'}') {
            return None;
        }
        let full_start = get_statements_or_class_elements(scope).last().map_or_else(
            || astnav::find_child_of_kind(container, Kind::OpenBraceToken, source_file).map(end),
            |&last| Some(end(last)),
        )?;
        let token = change_tracker.new_token(Kind::CloseBraceToken);
        token.set_loc(TextRange::new(full_start, close + 1));
        token.set_parent(Some(container));
        token
    };
    let insert_pos = change_tracker.get_adjusted_start_position(
        source_file,
        last_token,
        LeadingTriviaOption::None,
        false,
    );
    let new_line = change_tracker.new_line.clone();
    let prefix = if matches!(
        source_file.text().as_bytes().get(pos(last_token) as usize),
        Some(b'\n' | b'\r')
    ) {
        new_line.clone()
    } else {
        format!("{new_line}{new_line}")
    };
    change_tracker.insert_node_at(
        source_file,
        insert_pos,
        new_node,
        NodeOptions { prefix, suffix: new_line, ..Default::default() },
    );
    Some(())
}

fn get_containing_variable_declaration_if_in_list(
    node: P<Node>,
    scope: P<Node>,
) -> Option<P<Node>> {
    let mut previous = None;
    let mut current = Some(node);
    while let Some(node) = current
        && node != scope
    {
        if ast::is_variable_declaration(node)
            && node.initializer() == previous
            && previous.is_some()
            && node.parent().is_some_and(|parent| {
                ast::is_variable_declaration_list(parent)
                    && parent.as_variable_declaration_list().declarations.nodes().len() > 1
            })
        {
            return Some(node);
        }
        previous = Some(node);
        current = node.parent();
    }
    None
}

fn get_node_to_insert_property_before(max_pos: u32, scope: P<Node>) -> Option<P<Node>> {
    let members = scope.members();
    let mut previous_member = None;
    let mut all_properties = true;
    for &member in members {
        if pos(member) > max_pos {
            return previous_member.or_else(|| members.first().copied());
        }
        if all_properties && !ast::is_property_declaration(member) {
            if previous_member.is_some() {
                return Some(member);
            }
            all_properties = false;
        }
        previous_member = Some(member);
    }
    previous_member
}

fn get_node_to_insert_constant_before(node: P<Node>, scope: P<Node>) -> Option<P<Node>> {
    let mut previous_scope = None;
    let mut current = node;
    while current != scope {
        if is_scope(current) {
            previous_scope = Some(current);
        }
        current = current.parent()?;
    }

    let mut current = previous_scope.unwrap_or(node).parent()?;
    loop {
        if is_block_like(current) {
            let mut previous_statement = None;
            for &statement in current.statements() {
                if pos(statement) > pos(node) {
                    break;
                }
                previous_statement = Some(statement);
            }
            if previous_statement.is_none() && ast::is_case_clause(current) {
                return current
                    .parent()?
                    .parent()
                    .filter(|node| node.kind() == Kind::SwitchStatement);
            }
            return previous_statement;
        }
        if current == scope {
            return None;
        }
        current = current.parent()?;
    }
}
