use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use tsrs_core::context::Context;
use tsrs_core::{P, ResolutionMode, alloc_str};
use tsrs_lsproto as lsproto;
use tsrs_module::{
    DiagAndArgs, ResolutionData, ResolvedModule, ResolvedProjectReference,
    ResolvedTypeReferenceDirective, Resolver, ResolverOptions,
};
use tsrs_vfs::{FS, bundled, vfstest};

use tsrs_project::ModuleResolverFactory;
use tsrs_project::session::{Session, SessionInit, SessionOptions, new_session};

struct VirtualResolver {
    fallback: Box<dyn Resolver>,
    calls: Arc<AtomicUsize>,
    available: Arc<AtomicBool>,
}

impl VirtualResolver {
    fn lookup(&self, module_name: &str) -> Option<P<ResolvedModule>> {
        if module_name != "virtual:dep" || !self.available.load(Ordering::SeqCst) {
            return None;
        }
        self.calls.fetch_add(1, Ordering::SeqCst);
        Some(P::new(ResolvedModule {
            resolved_file_name: alloc_str("/virtual/dep.ts"),
            extension: alloc_str(".ts"),
            is_custom_resolution: true,
            ..Default::default()
        }))
    }
}

impl Resolver for VirtualResolver {
    fn resolve_module_name(
        &self,
        module_name: &str,
        containing_file: &str,
        resolution_mode: ResolutionMode,
        redirected_reference: Option<&dyn ResolvedProjectReference>,
    ) -> Result<(P<ResolvedModule>, Vec<DiagAndArgs>), String> {
        if let Some(resolved) = self.lookup(module_name) {
            return Ok((resolved, Vec::new()));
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
        if let Some(resolved) = self.lookup(module_name) {
            return Ok((resolved, Vec::new()));
        }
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

struct VirtualResolverFactory {
    calls: Arc<AtomicUsize>,
    available: Arc<AtomicBool>,
}

impl ModuleResolverFactory for VirtualResolverFactory {
    fn new_resolver(
        &self,
        _ctx: &Context,
        options: ResolverOptions<'static>,
    ) -> (Box<dyn Resolver>, Box<dyn FnOnce() + Send>) {
        (
            Box::new(VirtualResolver {
                fallback: Box::new(tsrs_module::new_resolver(options)),
                calls: Arc::clone(&self.calls),
                available: Arc::clone(&self.available),
            }),
            Box::new(|| {}),
        )
    }
}

fn setup(
    files: &[(&str, &str)],
    module_resolver_factory: Option<Arc<dyn ModuleResolverFactory>>,
) -> Arc<Session> {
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

const INDEX: &str = "import { dep } from \"virtual:dep\";\nexport const n: number = dep;\n";

fn semantic_diagnostic_codes(session: &Session, uri: &str) -> Vec<i32> {
    let ctx = Context::background();
    let uri = lsproto::DocumentUri(uri.to_string());
    session.did_open_file(&ctx, uri.clone(), 1, INDEX.to_string(), lsproto::LanguageKind::TYPE_SCRIPT);
    current_semantic_diagnostic_codes(session, &uri.0)
}

fn current_semantic_diagnostic_codes(session: &Session, uri: &str) -> Vec<i32> {
    let ctx = Context::background();
    let uri = lsproto::DocumentUri(uri.to_string());
    let ls = session.get_language_service(&ctx, &uri).unwrap();
    let program = ls.get_program();
    let file = program.get_source_file(&uri.0["file://".len()..]).unwrap();
    program.get_semantic_diagnostics(&ctx, Some(file)).iter().map(|d| d.code()).collect()
}

#[test]
fn configured_project_resolves_through_session_factory() {
    let files = [
        ("/p/tsconfig.json", r#"{"compilerOptions":{"strict":true,"module":"esnext","moduleResolution":"bundler"},"include":["src"]}"#),
        ("/p/src/index.ts", INDEX),
        ("/virtual/dep.ts", "export const dep = 1;"),
    ];

    let session = setup(&files, None);
    assert_eq!(semantic_diagnostic_codes(&session, "file:///p/src/index.ts"), vec![2307]);
    session.close();

    let calls = Arc::new(AtomicUsize::new(0));
    let session = setup(&files, Some(Arc::new(VirtualResolverFactory {
            calls: Arc::clone(&calls),
            available: Arc::new(AtomicBool::new(true)),
        })));
    assert_eq!(semantic_diagnostic_codes(&session, "file:///p/src/index.ts"), Vec::<i32>::new());
    assert!(calls.load(Ordering::SeqCst) > 0);
    session.close();
}

#[test]
fn inferred_project_resolves_through_session_factory() {
    let files = [("/q/index.ts", INDEX), ("/virtual/dep.ts", "export const dep = 1;")];
    let calls = Arc::new(AtomicUsize::new(0));
    let session = setup(&files, Some(Arc::new(VirtualResolverFactory {
            calls: Arc::clone(&calls),
            available: Arc::new(AtomicBool::new(true)),
        })));
    assert_eq!(semantic_diagnostic_codes(&session, "file:///q/index.ts"), Vec::<i32>::new());
    assert!(calls.load(Ordering::SeqCst) > 0);
    session.close();
}

#[test]
fn module_resolution_change_rebuilds_programs() {
    let files = [("/q/index.ts", INDEX), ("/virtual/dep.ts", "export const dep = 1;")];
    let available = Arc::new(AtomicBool::new(false));
    let session = setup(
        &files,
        Some(Arc::new(VirtualResolverFactory {
            calls: Arc::new(AtomicUsize::new(0)),
            available: Arc::clone(&available),
        })),
    );
    assert_eq!(semantic_diagnostic_codes(&session, "file:///q/index.ts"), vec![2307]);

    available.store(true, Ordering::SeqCst);
    assert_eq!(current_semantic_diagnostic_codes(&session, "file:///q/index.ts"), vec![2307]);

    session.did_change_module_resolution(&Context::background());
    assert_eq!(current_semantic_diagnostic_codes(&session, "file:///q/index.ts"), Vec::<i32>::new());
    session.close();
}
