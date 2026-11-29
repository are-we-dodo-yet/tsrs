use std::sync::Arc;

use tsrs_core::context::Context;
use tsrs_core::{P, ResolutionMode};
use tsrs_lsproto as lsproto;
use tsrs_module::{
    DiagAndArgs, ResolutionData, ResolvedModule, ResolvedProjectReference,
    ResolvedTypeReferenceDirective, Resolver, ResolverOptions,
};
use tsrs_vfs::{FS, bundled, vfstest};

use tsrs_project::ModuleResolverFactory;
use tsrs_project::session::{Session, SessionInit, SessionOptions, new_session};

struct FormatResolver {
    fallback: Box<dyn Resolver>,
}

impl Resolver for FormatResolver {
    fn resolve_module_name(
        &self,
        module_name: &str,
        containing_file: &str,
        resolution_mode: ResolutionMode,
        redirected_reference: Option<&dyn ResolvedProjectReference>,
    ) -> Result<(P<ResolvedModule>, Vec<DiagAndArgs>), String> {
        self.fallback.resolve_module_name(
            module_name,
            containing_file,
            resolution_mode,
            redirected_reference,
        )
    }

    fn resolve_module_name_from_directory(
        &self,
        module_name: &str,
        containing_directory: &str,
        resolution_mode: ResolutionMode,
    ) -> Result<(P<ResolvedModule>, Vec<DiagAndArgs>), String> {
        self.fallback.resolve_module_name_from_directory(
            module_name,
            containing_directory,
            resolution_mode,
        )
    }

    fn resolve_type_reference_directive(
        &self,
        type_reference_directive_name: &str,
        containing_file: &str,
        resolution_mode: ResolutionMode,
        redirected_reference: Option<&dyn ResolvedProjectReference>,
    ) -> (P<ResolvedTypeReferenceDirective>, Vec<DiagAndArgs>) {
        self.fallback.resolve_type_reference_directive(
            type_reference_directive_name,
            containing_file,
            resolution_mode,
            redirected_reference,
        )
    }

    fn get_resolution_data(&self) -> P<ResolutionData> {
        self.fallback.get_resolution_data()
    }

    fn get_implied_node_format(&self, file_name: &str) -> Option<ResolutionMode> {
        file_name.ends_with("/cjs.ts").then_some(ResolutionMode::COMMON_JS)
    }
}

struct FormatResolverFactory;

impl ModuleResolverFactory for FormatResolverFactory {
    fn new_resolver(
        &self,
        _ctx: &Context,
        options: ResolverOptions<'static>,
    ) -> (Box<dyn Resolver>, Box<dyn FnOnce() + Send>) {
        (
            Box::new(FormatResolver { fallback: Box::new(tsrs_module::new_resolver(options)) }),
            Box::new(|| {}),
        )
    }
}

const CJS: &str = "import dep = require(\"./dep\");\nexport const n: number = dep.dep;\n";

fn setup(module_resolver_factory: Option<Arc<dyn ModuleResolverFactory>>) -> Arc<Session> {
    let files = [
        ("/p/tsconfig.json", r#"{"compilerOptions":{"strict":true,"module":"preserve","moduleResolution":"bundler"},"include":["src"]}"#),
        ("/p/src/cjs.ts", CJS),
        ("/p/src/dep.ts", "export const dep = 1;"),
    ];
    let fs: Arc<dyn FS> = Arc::new(bundled::wrap_fs(Arc::new(vfstest::from_map(
        files.iter().map(|(k, v)| (k.to_string(), vfstest::MapFile::from(v.to_string()))),
        true,
    ))));
    new_session(&SessionInit {
        background_ctx: Context::background(),
        options: Arc::new(SessionOptions {
            current_directory: "/".to_string(),
            default_library_path: bundled::lib_path(),
            position_encoding: lsproto::PositionEncodingKind::UTF8,
            ..Default::default()
        }),
        fs,
        client: None,
        logger: None,
        npm_executor: None,
        spawner: None,
        content_mapper_logger: None,
        parse_cache: None,
        content_mapped_parse_cache: None,
        module_resolver_factory,
    })
}

fn implied_node_format(session: &Session) -> ResolutionMode {
    let ctx = Context::background();
    let uri = lsproto::DocumentUri("file:///p/src/cjs.ts".to_string());
    session.did_open_file(&ctx, uri.clone(), 1, CJS.to_string(), lsproto::LanguageKind::TYPE_SCRIPT);
    let ls = session.get_language_service(&ctx, &uri).unwrap();
    let program = ls.get_program();
    let file = program.get_source_file("/p/src/cjs.ts").unwrap();
    program.get_implied_node_format_for_emit(file)
}

#[test]
fn resolver_supplies_implied_node_format() {
    let session = setup(None);
    assert_eq!(implied_node_format(&session), ResolutionMode::NONE);
    session.close();

    let session = setup(Some(Arc::new(FormatResolverFactory)));
    assert_eq!(implied_node_format(&session), ResolutionMode::COMMON_JS);
    session.close();
}
