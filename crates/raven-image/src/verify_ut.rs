// SPDX-License-Identifier: BSD-3-Clause
use super::*;

fn part() -> Partition {
    Partition {
        index: 1,
        start_lba: 2048,
        last_lba: 4095,
        name: "BOOT".into(),
    }
}

fn manifest(extra: &str) -> Vec<u8> {
    format!(
        r#"{{"verification":"passed","dirty":false,"profile":"any","platform":"any",
        "architecture":"any","version":"1.2.3","sha256":"{}","size":10,
        "partitions":[{{"index":1,"name":"BOOT","start_lba":2048,"sectors":2048}}]{extra}}}"#,
        "a".repeat(64)
    )
    .into_bytes()
}

#[test]
fn manifest_accepts_generic_profiles_and_checks_layout() {
    let data = parse_manifest(&manifest(""), &[part()]).unwrap();
    assert_eq!(data.profile.as_deref(), Some("any"));
    assert!(!data.developer_modified);
    assert!(parse_manifest(&manifest(""), &[]).is_err());
}

#[test]
fn developer_manifest_is_never_official() {
    let raw = format!(
        r#"{{"kind":"raven-sdk-composed-image","developer_modified":true,
        "verification":"developer-modified","sha256":"{}","size":10,
        "partitions":[{{"index":1,"name":"BOOT","start_lba":2048,"sectors":2048}}]}}"#,
        "b".repeat(64)
    );
    let data = parse_manifest(raw.as_bytes(), &[part()]).unwrap();
    assert!(data.developer_modified);
}

#[test]
fn checksum_parser_requires_matching_name_and_digest() {
    let digest = "c".repeat(64);
    assert_eq!(
        parse_checksum(format!("{digest}  os.img\n").as_bytes(), "os.img").unwrap(),
        digest
    );
    assert_eq!(
        parse_checksum(format!("{digest} *os.img\n").as_bytes(), "os.img").unwrap(),
        digest
    );
    assert!(parse_checksum(format!("{digest}  other.img\n").as_bytes(), "os.img").is_err());
    assert!(parse_checksum(b"short  os.img\n", "os.img").is_err());
}
