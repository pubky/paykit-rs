//! The bindings preparation step guards every generated host callback wrapper, and refuses
//! generated text it doesn't recognise (`tests/prepare_bindings_test.py`). The package builds
//! refuse a library or generated source with the constructor for local development (`build.sh`).

use std::path::Path;

#[test]
fn test_bindings_preparation_guards_every_callback_wrapper() {
    let suite = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/prepare_bindings_test.py"
    );
    let out = std::process::Command::new("python3")
        .args(["-I", "-B", suite])
        .output()
        .expect("python3 runs the preparation tests");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The name UniFFI exports `WalletHost::new_local_development` under.
const LOCAL_DEVELOPMENT: &str = "uniffi_paykit_fn_constructor_wallethost_new_local_development";

/// Runs `refuse_local_dispatch` of `build.sh` on `file`: whether it passes, and its error text.
fn refuse_local_dispatch(file: &Path) -> (bool, String) {
    let out = std::process::Command::new("bash")
        .args(["-c", r#"source "$1" && refuse_local_dispatch "$2""#, "bash"])
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/build.sh"))
        .arg(file)
        .output()
        .expect("bash runs the check");
    let error = String::from_utf8_lossy(&out.stderr).into_owned();
    (out.status.success(), error)
}

#[test]
fn test_package_check_refuses_a_build_for_local_development() {
    let dir = tempfile::tempdir().expect("a directory");
    let file = dir.path().join("libpaykit.so");
    let symbols = [
        b"\x7fELF\x02\x01\x00\xff".as_slice(),
        b"uniffi_paykit_fn_constructor_wallethost_new\x00",
        LOCAL_DEVELOPMENT.as_bytes(),
        b"\x00\x8b\xfe",
    ];
    std::fs::write(&file, symbols.concat()).expect("a library");
    let (passed, error) = refuse_local_dispatch(&file);
    assert!(!passed);
    assert!(error.contains("Built for local development"), "{error}");
}

#[test]
fn test_package_check_accepts_production_names() {
    let dir = tempfile::tempdir().expect("a directory");
    let file = dir.path().join("libpaykit.so");
    let symbols = b"\x7fELF\x02\x01\x00\xffuniffi_paykit_fn_constructor_wallethost_new\x00\
        uniffi_paykit_fn_method_wallethost_complete_enrollment\x00\x8b\xfe";
    std::fs::write(&file, symbols).expect("a library");
    assert_eq!(refuse_local_dispatch(&file), (true, String::new()));
}

#[test]
fn test_package_check_refuses_a_missing_file() {
    let dir = tempfile::tempdir().expect("a directory");
    let (passed, error) = refuse_local_dispatch(&dir.path().join("libpaykit.so"));
    assert!(!passed);
    assert!(error.contains("Missing or empty file"), "{error}");
}

/// The check looks for a name, so after a rename it would pass every build.
#[cfg(feature = "local-dispatch")]
#[test]
fn test_package_check_looks_for_the_exported_name() {
    let exported = std::any::type_name_of_val(
        &crate::local_dispatch::uniffi_paykit_fn_constructor_wallethost_new_local_development,
    );
    assert_eq!(exported.rsplit("::").next(), Some(LOCAL_DEVELOPMENT));
}
