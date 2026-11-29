use std::sync::Arc;

use tsrs_core::context::Context;
use tsrs_ls::lsutil::parse_user_preferences;
use tsrs_lsproto as lsproto;
use tsrs_lsproto::Json;
use tsrs_vfs::{FS, bundled, vfstest};

use tsrs_project::session::{Session, SessionInit, SessionOptions, new_session};

const INDEX: &str = "getVal";

fn setup() -> Arc<Session> {
    let files = [
        ("/p/tsconfig.json", r#"{"compilerOptions":{"strict":true,"module":"esnext","moduleResolution":"bundler"},"include":["src"]}"#),
        ("/p/src/index.ts", INDEX),
        ("/p/src/other.ts", "/** Returns the value. */\nexport function getValue(): number {\n  return 1;\n}\n"),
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

fn resolved_detail(session: &Session) -> String {
    let ctx = Context::background();
    let uri = lsproto::DocumentUri("file:///p/src/index.ts".to_string());
    session.did_open_file(&ctx, uri.clone(), 1, INDEX.to_string(), lsproto::LanguageKind::TYPE_SCRIPT);
    let ctx = tsrs_project::with_checker_data_lease(&ctx);
    let _lease = tsrs_project::enter_checker_data_lease(&ctx);
    session.get_language_service(&ctx, &uri).unwrap();
    let ls = session
        .get_language_service_with_auto_imports(&ctx, &session.snapshot(), &uri)
        .unwrap();
    let response = ls
        .provide_completion(&ctx, &uri, lsproto::Position { line: 0, character: 6 }, None)
        .unwrap();
    let item = response
        .list
        .unwrap()
        .items
        .into_iter()
        .find(|item| item.label == "getValue")
        .unwrap();
    let data = item.data.clone();
    let resolved = ls.resolve_completion_item(&ctx, item, data.as_ref()).unwrap();
    tsrs_core::json::marshal(&resolved.to_json()).unwrap()
}

#[test]
fn auto_import_completion_details_are_opt_in() {
    let session = setup();
    let resolved = resolved_detail(&session);
    assert!(resolved.contains("Add import from"), "{resolved}");
    assert!(!resolved.contains("function getValue(): number"), "{resolved}");
    session.close();

    let session = setup();
    let tsrs_core::json::Value::Object(config) = tsrs_core::json::unmarshal(
        r#"{"typescript":{"preferences":{"autoImportCompletionDetails":true}}}"#,
    )
    .unwrap() else {
        unreachable!()
    };
    session.initialize_with_user_config(parse_user_preferences(&config));
    let resolved = resolved_detail(&session);
    assert!(resolved.contains("Add import from"), "{resolved}");
    assert!(resolved.contains("function getValue(): number"), "{resolved}");
    assert!(resolved.contains("Returns the value."), "{resolved}");
    session.close();
}
