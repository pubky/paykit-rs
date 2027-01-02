//! A payment's proof is decoded and never refused for what it says (Paykit wire 4.10).

use crate::opaque::read_proof;

#[test]
fn test_opaque_proof_that_reads_is_carried() {
    // The payment is made: a proof is never refused for its numbers or its members.
    for json in [
        r#"{"settlement":"a1","fee":1.50}"#,
        r#"{"settlement":18446744073709551617}"#,
        r#"{"tx":"a","tx":"b"}"#,
    ] {
        assert!(read_proof(json.as_bytes()).is_some(), "{json}");
    }
    assert!(read_proof(b"[]").is_none());
    assert!(read_proof(b"{").is_none());
}
