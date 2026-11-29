use tsrs_ast::SourceFile;
use tsrs_compiler::Program;
use tsrs_core::context::Context;
use tsrs_core::{P, TextRange};
use tsrs_lsproto as lsproto;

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

pub struct RefactorAction {
    pub(crate) description: String,
    pub(crate) kind: lsproto::CodeActionKind,
    pub(crate) edit: lsproto::WorkspaceEdit,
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
                    actions.push(lsproto::CommandOrCodeAction {
                        code_action: Some(lsproto::CodeAction {
                            title: action.description,
                            kind: Some(action.kind),
                            edit: Some(action.edit),
                            ..Default::default()
                        }),
                        ..Default::default()
                    });
                }
            }
        }
        Ok(())
    }
}
