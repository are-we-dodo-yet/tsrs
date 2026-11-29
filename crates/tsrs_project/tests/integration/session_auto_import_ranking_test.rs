use std::sync::Arc;

use tsrs_core::context::Context;
use tsrs_ls::lsutil::parse_user_preferences;
use tsrs_lsproto as lsproto;
use tsrs_lsproto::Json;
use tsrs_vfs::{FS, bundled, vfstest};

use tsrs_project::session::{Session, SessionInit, SessionOptions, new_session};

const INDEX: &str = "useThing();";

fn setup() -> Arc<Session> {
    let files = [
        ("/p/tsconfig.json", r#"{"compilerOptions":{"strict":true,"module":"esnext","moduleResolution":"bundler"},"include":["src"]}"#),
        ("/p/package.json", r#"{"dependencies":{"lib":"1.0.0"}}"#),
        ("/p/src/index.ts", INDEX),
        ("/p/src/other.ts", "import \"lib/hooks\";\nimport \"lib/compat\";\n"),
        (
            "/p/node_modules/lib/package.json",
            r#"{"name":"lib","version":"1.0.0","exports":{"./hooks":{"types":"./hooks.d.ts"},"./compat":{"types":"./compat.d.ts"}}}"#,
        ),
        ("/p/node_modules/lib/hooks.d.ts", "export declare function useThing(): number;\n"),
        ("/p/node_modules/lib/compat.d.ts", "export { useThing } from \"./hooks\";\n"),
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
        module_resolver_factory: None,
    })
}

fn first_fix_imports_hooks(session: &Session) -> bool {
    let ctx = Context::background();
    let uri = lsproto::DocumentUri("file:///p/src/index.ts".to_string());
    session.did_open_file(&ctx, uri.clone(), 1, INDEX.to_string(), lsproto::LanguageKind::TYPE_SCRIPT);
    let ctx = tsrs_project::with_checker_data_lease(&ctx);
    let _lease = tsrs_project::enter_checker_data_lease(&ctx);
    session.get_language_service(&ctx, &uri).unwrap();
    let ls = session
        .get_language_service_with_auto_imports(&ctx, &session.snapshot(), &uri)
        .unwrap();
    let params = lsproto::CodeActionParams::from_json(
        &tsrs_core::json::unmarshal(
            r#"{"textDocument":{"uri":"file:///p/src/index.ts"},"range":{"start":{"line":0,"character":0},"end":{"line":0,"character":8}},"context":{"diagnostics":[{"range":{"start":{"line":0,"character":0},"end":{"line":0,"character":8}},"severity":1,"code":2304,"source":"ts","message":"Cannot find name 'useThing'."}],"only":["quickfix"]}}"#,
        )
        .unwrap(),
    )
    .unwrap();
    let response = ls.provide_code_actions(&ctx, &params).unwrap();
    let response = tsrs_core::json::marshal(&response.to_json()).unwrap();
    let hooks = response.find("lib/hooks").unwrap();
    let compat = response.find("lib/compat").unwrap();
    hooks < compat
}

#[test]
fn auto_import_prefers_declaring_module_when_enabled() {
    let session = setup();
    assert!(!first_fix_imports_hooks(&session));
    session.close();

    let session = setup();
    let tsrs_core::json::Value::Object(config) = tsrs_core::json::unmarshal(
        r#"{"typescript":{"preferences":{"autoImportPreferDeclaringModule":true}}}"#,
    )
    .unwrap() else {
        unreachable!()
    };
    session.initialize_with_user_config(parse_user_preferences(&config));
    assert!(first_fix_imports_hooks(&session));
    session.close();
}
