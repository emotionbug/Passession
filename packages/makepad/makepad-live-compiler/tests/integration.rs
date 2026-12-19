use makepad_live_compiler::{compiled, live_parser::LiveParser, *};

fn module(path: &str) -> LiveModuleId {
    LiveModuleId::from_str(path).unwrap()
}

fn main_type() -> LiveTypeInfo {
    LiveTypeInfo {
        live_type: LiveType::of::<()>(),
        type_name: LiveId::from_str("Main"),
        module_id: module("app::main"),
        live_ignore: false,
        fields: Vec::new(),
    }
}

fn register(registry: &mut LiveRegistry, path: &str, source: &str) -> LiveFileId {
    let bytes = compiled::compile(source, 0).unwrap();
    registry.register_live_file(path, "", module(path), &bytes, vec![], TextPos::default())
}

#[test]
fn compiled_design_relocates_tokens_types_and_strings_like_an_edit() {
    let mut reg = LiveRegistry::default();
    register(&mut reg, "app::base", "pub Base = {height: 10}");
    let source = r#"use app::base::*;
        Main = {{Main}} { text: "한글 𐐷", icon: dep("crate://self/icon.svg"),
        item: <Base> {color: #f00}, child: {{Child}}<Base> {},
        offset: vec2(1.0, -2.0), result: (1.0 + 2.0) }
    "#;
    let base = TextPos {
        line: 9,
        column: 13,
    };
    let bytes = compiled::compile(source, 2).unwrap();
    let mut child = main_type();
    child.live_type = LiveType::of::<u32>();
    let file = reg.register_live_file(
        "main.rs",
        "",
        module("app::main"),
        &bytes,
        vec![main_type(), child],
        base,
    );
    let doc = &reg.live_files[file.to_index()].original;
    let tokens = LiveRegistry::tokenize_from_str(source, base, file).unwrap();
    let parsed = LiveParser::parse_live_document(
        &tokens,
        &[LiveType::of::<()>(), LiveType::of::<u32>()],
        file,
    )
    .unwrap();
    assert_eq!(doc.tokens, tokens);
    assert_eq!(doc.nodes, parsed.nodes);
    assert_eq!(doc.identifiers, parsed.identifiers);
    assert!(doc.nodes.iter().any(|node| matches!(node.value, LiveValue::Deref {live_type, ..} if live_type == LiveType::of::<u32>())));
    assert!(doc.nodes.iter().all(|node| node
        .origin
        .token_id()
        .is_none_or(|id| id.file_id() == Some(file))));
    assert!(compiled::compile(source, 1).is_err());
}

#[test]
fn shared_imports_expand_before_consumers_and_rebind_after_edit() {
    let mut reg = LiveRegistry::default();
    let main = register(
        &mut reg,
        "app::main",
        "use app::left::*; use app::right::*; Main = {a: <Left> {}, b: <Right> {}}",
    );
    register(
        &mut reg,
        "app::left",
        "use app::base::*; pub Left = <Base> {}",
    );
    register(
        &mut reg,
        "app::right",
        "use app::base::Base; pub Right = <Base> {}",
    );
    register(&mut reg, "app::base", "pub Base = {height: 12}");
    reg.main_module = Some(main_type());
    let mut errors = Vec::new();
    reg.expand_all_documents(&mut errors);
    assert!(errors.is_empty(), "{errors:?}");
    let heights = |reg: &LiveRegistry| {
        reg.live_files[main.to_index()]
            .expanded
            .nodes
            .iter()
            .filter(|node| node.id == LiveId::from_str("height"))
            .map(|node| node.value.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(heights(&reg), [LiveValue::Int64(12), LiveValue::Int64(12)]);
    reg.process_file_changes(
        vec![LiveFileChange {
            file_name: "app::base".into(),
            content: "live_design! {pub Base = {height: 27}}".into(),
        }],
        &mut errors,
    );
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(heights(&reg), [LiveValue::Int64(27), LiveValue::Int64(27)]);
}

#[test]
fn circular_dependencies_report_an_error_before_expanding_any_consumer() {
    let mut reg = LiveRegistry::default();
    register(
        &mut reg,
        "app::main",
        "use app::other::*; pub Main = <Other> {}",
    );
    register(
        &mut reg,
        "app::other",
        "use app::main::*; pub Other = <Main> {}",
    );
    reg.main_module = Some(main_type());
    let mut errors = Vec::new();
    reg.expand_all_documents(&mut errors);
    assert_eq!(errors.len(), 1);
    assert!(errors[0].message.contains("Circular live import"));
    assert!(reg
        .live_files
        .iter()
        .all(|file| file.expanded.nodes.is_empty()));
}
