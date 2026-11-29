use std::sync::Arc;

use tsrs_core::context::Context;
use tsrs_core::{P, ResolutionMode, alloc_str};
use tsrs_lsproto::Json;
use tsrs_lsproto as lsproto;
use tsrs_module::{
    DiagAndArgs, ResolutionData, ResolvedModule, ResolvedProjectReference,
    ResolvedTypeReferenceDirective, Resolver, ResolverOptions,
};
use tsrs_vfs::{FS, bundled, vfstest};

use tsrs_project::ModuleResolverFactory;
use tsrs_project::session::{Session, SessionInit, SessionOptions, new_session};

struct AliasResolver {
    fallback: Box<dyn Resolver>,
}

impl Resolver for AliasResolver {
    fn resolve_module_name(
        &self,
        module_name: &str,
        containing_file: &str,
        resolution_mode: ResolutionMode,
        redirected_reference: Option<&dyn ResolvedProjectReference>,
    ) -> Result<(P<ResolvedModule>, Vec<DiagAndArgs>), String> {
        if module_name == "virtual:dep" {
            return Ok((
                P::new(ResolvedModule {
                    resolved_file_name: alloc_str("/virtual/dep.d.ts"),
                    extension: alloc_str(".d.ts"),
                    is_custom_resolution: true,
                    ..Default::default()
                }),
                Vec::new(),
            ));
        }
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
}

struct AliasResolverFactory;

impl ModuleResolverFactory for AliasResolverFactory {
    fn new_resolver(
        &self,
        _ctx: &Context,
        options: ResolverOptions<'static>,
    ) -> (Box<dyn Resolver>, Box<dyn FnOnce() + Send>) {
        (
            Box::new(AliasResolver { fallback: Box::new(tsrs_module::new_resolver(options)) }),
            Box::new(|| {}),
        )
    }
}

const INDEX: &str = "getVal";

fn setup(module_resolver_factory: Option<Arc<dyn ModuleResolverFactory>>) -> Arc<Session> {
    let files = [
        ("/p/tsconfig.json", r#"{"compilerOptions":{"strict":true,"module":"esnext","moduleResolution":"bundler"},"include":["src"]}"#),
        ("/p/package.json", r#"{"dependencies":{"pkg":"1.0.0"}}"#),
        ("/p/src/index.ts", INDEX),
        ("/p/src/other.ts", "import \"pkg\";\n"),
        ("/p/node_modules/pkg/package.json", r#"{"name":"pkg","version":"1.0.0","types":"./index.d.ts"}"#),
        ("/p/node_modules/pkg/index.d.ts", "export { getValue } from \"virtual:dep\";\n"),
        ("/virtual/dep.d.ts", "export declare function getValue(): number;\n"),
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

fn offers_get_value(session: &Session) -> bool {
    let ctx = Context::background();
    let uri = lsproto::DocumentUri("file:///p/src/index.ts".to_string());
    session.did_open_file(&ctx, uri.clone(), 1, INDEX.to_string(), lsproto::LanguageKind::TYPE_SCRIPT);
    let ctx = tsrs_project::with_checker_data_lease(&ctx);
    let _lease = tsrs_project::enter_checker_data_lease(&ctx);
    let ls = session
        .get_language_service_with_auto_imports(&ctx, &session.snapshot(), &uri)
        .unwrap();
    let response = ls
        .provide_completion(&ctx, &uri, lsproto::Position { line: 0, character: 6 }, None)
        .unwrap();
    tsrs_core::json::marshal(&response.to_json()).unwrap().contains("\"getValue\"")
}

#[test]
fn auto_import_index_resolves_through_session_factory() {
    let session = setup(None);
    assert!(!offers_get_value(&session));
    session.close();

    let session = setup(Some(Arc::new(AliasResolverFactory)));
    assert!(offers_get_value(&session));
    session.close();
}
