use tsrs_ast::SourceFile;
use tsrs_compiler::Program;
use tsrs_core::context::Context;
use tsrs_core::json;
use tsrs_core::{P, TextRange};
use tsrs_lsproto::{self as lsproto, Json as _};

use crate::languageservice::LanguageService;
use crate::spanmap::Feature;

// Refactors are not in the Go language service yet. The shape follows the provider list of code fixes
// (codeactions.go) and the TypeScript 6.0 refactor provider (src/services/refactorProvider.ts): a provider
// declares its kinds and returns the actions available for the requested range, with their edits.
pub struct RefactorProvider {
    pub(crate) kinds: &'static [lsproto::CodeActionKind],
    pub(crate) get_refactor_actions: fn(
        ctx: &Context,
        refactor_context: &RefactorContext,
    ) -> Result<Vec<RefactorAction>, lsproto::Error>,
}

pub struct RefactorContext<'a> {
    pub(crate) source_file: P<SourceFile>,
    pub(crate) span: TextRange,
    pub(crate) program: &'static Program,
    pub(crate) ls: &'a LanguageService,
    pub(crate) uri: &'a lsproto::DocumentUri,
    pub(crate) trigger_kind: Option<lsproto::CodeActionTriggerKind>,
}

#[derive(Default)]
pub struct RefactorAction {
    pub(crate) description: String,
    pub(crate) kind: lsproto::CodeActionKind,
    pub(crate) edit: lsproto::WorkspaceEdit,
    pub(crate) disabled_reason: Option<String>,
    pub(crate) rename_position: Option<lsproto::Position>,
}

pub(crate) fn rename_position_after_edits(
    ls: &LanguageService,
    source_file: P<SourceFile>,
    edits: &[lsproto::TextEdit],
    rename_location: usize,
) -> lsproto::Position {
    let text = source_file.text();
    let mut changes = edits
        .iter()
        .map(|edit| {
            (
                ls.converters.line_and_character_to_position(&source_file, edit.range.start)
                    as usize,
                ls.converters.line_and_character_to_position(&source_file, edit.range.end)
                    as usize,
                edit.new_text.as_str(),
            )
        })
        .collect::<Vec<_>>();
    changes.sort_by_key(|&(start, _, _)| start);
    let mut new_text = String::with_capacity(text.len());
    let mut last = 0;
    for (start, end, replacement) in changes {
        new_text.push_str(&text[last..start]);
        new_text.push_str(replacement);
        last = end;
    }
    new_text.push_str(&text[last..]);
    let before = &new_text[..rename_location.min(new_text.len())];
    let line_start = before.rfind('\n').map_or(0, |index| index + 1);
    lsproto::Position {
        line: u32::try_from(before.matches('\n').count()).unwrap_or(u32::MAX),
        character: u32::try_from(before[line_start..].encode_utf16().count()).unwrap_or(u32::MAX),
    }
}

fn refactor_providers() -> &'static [&'static RefactorProvider] {
    static PROVIDERS: std::sync::LazyLock<Vec<&'static RefactorProvider>> =
        std::sync::LazyLock::new(|| {
            vec![
                &*crate::codeactions_inferfunctionreturntype::INFER_FUNCTION_RETURN_TYPE_PROVIDER,
                &*crate::codeactions_movetonewfile::MOVE_TO_NEW_FILE_PROVIDER,
            ]
        });
    &PROVIDERS
}

fn wants_refactors(only: Option<&[lsproto::CodeActionKind]>) -> bool {
    match only {
        None => true,
        Some(only) => {
            only.is_empty()
                || only.iter().any(|&kind| {
                    kind.0.is_empty()
                        || kind.contains(lsproto::CodeActionKind::REFACTOR)
                        || lsproto::CodeActionKind::REFACTOR.contains(kind)
                })
        }
    }
}

fn provider_matches_only(
    provider: &RefactorProvider,
    only: Option<&[lsproto::CodeActionKind]>,
) -> bool {
    match only {
        None => true,
        Some(only) => {
            only.is_empty()
                || only.iter().any(|&requested| {
                    requested.0.is_empty()
                        || provider.kinds.iter().any(|&kind| requested.contains(kind))
                })
        }
    }
}

fn action_matches_only(
    kind: lsproto::CodeActionKind,
    only: Option<&[lsproto::CodeActionKind]>,
) -> bool {
    match only {
        None => true,
        Some(only) => {
            only.is_empty()
                || only
                    .iter()
                    .any(|&requested| requested.0.is_empty() || requested.contains(kind))
        }
    }
}

impl LanguageService {
    pub(crate) fn provide_refactor_actions(
        &self,
        ctx: &Context,
        params: &lsproto::CodeActionParams,
        program: &'static Program,
        file: P<SourceFile>,
        actions: &mut Vec<lsproto::CommandOrCodeAction>,
    ) -> Result<(), lsproto::Error> {
        let only = params.context.only.as_deref();
        if !wants_refactors(only) {
            return Ok(());
        }
        let disabled_support =
            lsproto::get_client_capabilities(ctx).text_document.code_action.disabled_support;
        for mapped in
            self.converters.from_lsp_range_for_source_file(file, params.range, Feature::CodeActions)
        {
            let refactor_context = RefactorContext {
                source_file: mapped.script,
                span: mapped.span,
                program,
                ls: self,
                uri: &params.text_document.uri,
                trigger_kind: params.context.trigger_kind,
            };
            for &provider in refactor_providers() {
                if !provider_matches_only(provider, only) {
                    continue;
                }
                for action in (provider.get_refactor_actions)(ctx, &refactor_context)? {
                    if !action_matches_only(action.kind, only) {
                        continue;
                    }
                    let mut code_action = lsproto::CodeAction {
                        title: action.description,
                        kind: Some(action.kind),
                        ..Default::default()
                    };
                    if let Some(reason) = action.disabled_reason {
                        if !disabled_support {
                            continue;
                        }
                        code_action.disabled = Some(lsproto::CodeActionDisabled { reason });
                    } else {
                        code_action.edit = Some(action.edit);
                        if let Some(position) = action.rename_position {
                            code_action.command = Some(lsproto::Command {
                                title: String::new(),
                                tooltip: None,
                                command: "editor.action.rename".to_string(),
                                arguments: Some(vec![json::Value::Array(vec![
                                    json::Value::String(params.text_document.uri.0.clone()),
                                    position.to_json(),
                                ])]),
                            });
                        }
                    }
                    actions.push(lsproto::CommandOrCodeAction {
                        code_action: Some(code_action),
                        ..Default::default()
                    });
                }
            }
        }
        Ok(())
    }
}
