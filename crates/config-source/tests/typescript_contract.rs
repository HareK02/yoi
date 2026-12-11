#[path = "../examples/support/typescript.rs"]
mod typescript;

use std::fs;
use ts_rs::TS;

#[test]
fn exports_typescript_contract() {
    let generated = typescript::generated().unwrap();
    typescript::check(&generated, &typescript::destination()).unwrap();
}

#[test]
fn export_check_rejects_missing_extra_stale_and_real_type_changes() {
    let generated = typescript::generated().unwrap();
    let output = tempfile::tempdir().unwrap();
    typescript::write(&generated, output.path()).unwrap();
    typescript::check(&generated, output.path()).unwrap();

    let name = "VirtualPath.ts";
    fs::remove_file(output.path().join(name)).unwrap();
    assert!(
        typescript::check(&generated, output.path())
            .unwrap_err()
            .to_string()
            .contains("missing=[\"VirtualPath.ts\"]")
    );
    typescript::write(&generated, output.path()).unwrap();

    fs::write(
        output.path().join("Extra.ts"),
        "export type Extra = string;\n",
    )
    .unwrap();
    assert!(
        typescript::check(&generated, output.path())
            .unwrap_err()
            .to_string()
            .contains("extra=[\"Extra.ts\"]")
    );
    typescript::write(&generated, output.path()).unwrap();
    assert!(!output.path().join("Extra.ts").exists());

    // Whitespace within a literal is a real type difference, not formatting noise.
    let literal = tempfile::tempdir().unwrap();
    let literal_expected = [(
        name.to_string(),
        b"export type VirtualPath = 'a b';\n".to_vec(),
    )]
    .into_iter()
    .collect();
    typescript::write(&literal_expected, literal.path()).unwrap();
    fs::write(
        literal.path().join(name),
        "export type VirtualPath = 'ab';\n",
    )
    .unwrap();
    assert!(
        typescript::check(&literal_expected, literal.path())
            .unwrap_err()
            .to_string()
            .contains("stale=[\"VirtualPath.ts\"]")
    );

    // Generate a changed Rust type, rather than only mutating a saved snapshot.
    #[derive(TS)]
    #[ts(rename = "VirtualPath")]
    #[allow(dead_code)]
    struct ChangedVirtualPath {
        value: u32,
    }
    ChangedVirtualPath::export_all(&ts_rs::Config::default().with_out_dir(output.path())).unwrap();
    typescript::format(output.path()).unwrap();
    let changed = typescript::read(output.path()).unwrap();
    assert_ne!(changed[name], generated[name]);
    let expected = tempfile::tempdir().unwrap();
    typescript::write(&generated, expected.path()).unwrap();
    assert!(
        typescript::check(&changed, expected.path())
            .unwrap_err()
            .to_string()
            .contains("stale=[\"VirtualPath.ts\"]")
    );
}

#[test]
fn formatter_failure_is_not_a_successful_export() {
    let output = tempfile::tempdir().unwrap();
    fs::write(
        output.path().join("Invalid.ts"),
        "export type Invalid = {\n",
    )
    .unwrap();
    assert!(
        typescript::format(output.path())
            .unwrap_err()
            .to_string()
            .contains("Deno formatting failed")
    );
}

#[test]
fn explicit_generation_is_byte_idempotent() {
    let generated = typescript::generated().unwrap();
    let output = tempfile::tempdir().unwrap();
    typescript::write(&generated, output.path()).unwrap();
    let first = typescript::read(output.path()).unwrap();
    typescript::write(&typescript::generated().unwrap(), output.path()).unwrap();
    assert_eq!(first, typescript::read(output.path()).unwrap());
}
