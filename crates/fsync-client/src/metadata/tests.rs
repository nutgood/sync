use super::*;
use crate::objects::tests::setup;
use pollster::block_on;

#[test]
fn canonical_identity_and_invalid_definitions() {
    let definition = MetaSchema::new("music", 1)
        .required("artist", MetaType::Text)
        .optional("tags", MetaType::Text.list());
    let reversed = MetaSchema::new("music", 1)
        .optional("tags", MetaType::Text.list())
        .required("artist", MetaType::Text);
    assert_eq!(definition.code_hash(), reversed.code_hash());
    for different in [
        MetaSchema::new("music", 1)
            .optional("artist", MetaType::Text)
            .optional("tags", MetaType::Text.list()),
        MetaSchema::new("music", 1)
            .required("artist", MetaType::Text)
            .optional("tags", MetaType::Text),
    ] {
        assert_ne!(definition.code_hash(), different.code_hash());
    }
    for bad in [
        MetaSchema::new("", 1).required("field", MetaType::Text),
        MetaSchema::new("music", 0).optional("field", MetaType::Text),
        MetaSchema::new("music", 1),
        MetaSchema::new("music", 1).optional("fsync.schema", MetaType::Text),
        MetaSchema::new("music", 1).optional("a\0b", MetaType::Bool),
        MetaSchema::new("music", 1).optional("x".repeat(256), MetaType::Text),
        definition.clone().optional("artist", MetaType::Int),
        definition.optional("deep", (0..17).fold(MetaType::Bool, |t, _| t.list())),
    ] {
        assert!(bad.check().is_err());
    }
}

#[test]
fn malformed_optional_data_and_invalid_markers_are_distinct_from_absence() {
    let (_srv, _device, space) = setup("typed-malformed@example.org");
    let library = space
        .define_metadata(MetaSchema::new("music", 1).optional("tags", MetaType::Text.list().list()))
        .unwrap();
    let mut raw = Raw::new();
    let report = library.inspect(&raw);
    assert!(report.is_valid() && report.written.is_none());
    raw.insert("tags".into(), vec![0xf6]);
    assert_eq!(
        library.inspect(&raw).diagnostics,
        [Diagnostic::InvalidEncoding("tags".into())]
    );
    raw.insert(
        "tags".into(),
        MetaValue::List(vec![MetaValue::List(vec![MetaValue::Int(2)])]).to_bytes(),
    );
    assert!(matches!(library.inspect(&raw).diagnostics.as_slice(),
        [Diagnostic::WrongType{path, expected: MetaType::Text,..}] if path == "tags[0][0]"));
    raw.insert(library.key(1), MetaValue::Int(1).to_bytes());
    assert_eq!(
        library.inspect(&raw).diagnostics[0],
        Diagnostic::InvalidMarker
    );
}

#[test]
fn adopt_raw_fields_and_reject_oversized_updates_without_a_partial_write() {
    let (_srv, device, space) = setup("typed-bounds@example.org");
    block_on(async {
        let node = space.node("/").await.unwrap().unwrap();
        let big = MetaValue::Bytes(vec![3; 16381]);
        let mut schema = MetaSchema::new("samples", 1);
        for name in ["a", "b", "c", "d"] {
            schema = schema.optional(name, MetaType::Bytes);
        }
        let library = space.define_metadata(schema).unwrap();
        node.meta().set("a", big.clone()).await.unwrap();
        let typed = node.typed_meta(&library).unwrap();
        let report = typed.inspect().await.unwrap();
        assert!(report.is_valid() && report.written.is_none());
        typed
            .patch(std::iter::empty::<(&str, Option<MetaValue>)>())
            .await
            .unwrap();
        device.flush().await.unwrap();
        assert_eq!(
            typed.inspect().await.unwrap().written,
            Some(library.revision())
        );
        assert!(
            typed
                .patch(["b", "c", "d"].map(|name| (name, Some(big.clone()))))
                .await
                .is_err()
        );
        assert!(space.pending().await.unwrap().is_empty());
        assert!(typed.get("b").await.unwrap().is_none());
        assert!(typed.get("a").await.unwrap() == Some(big));
    })
}
