// SPDX-License-Identifier: BSD-3-Clause
use super::*;

const EXAMPLE: &str = r#"
version = 1

[remove]
files = [
    "/etc/obsolete.conf",
    "/usr/local/bin/old-app",
    "/var/db/hello/old.db",
]

directories = [
    "/usr/local/share/old-app",
]
"#;

#[test]
fn parses_spec_version_one_example() {
    let manifest = parse_overlay_manifest(EXAMPLE).unwrap();
    assert_eq!(manifest.version, 1);
    assert_eq!(
        manifest.remove.files,
        [
            "/etc/obsolete.conf",
            "/usr/local/bin/old-app",
            "/var/db/hello/old.db"
        ]
    );
    assert_eq!(manifest.remove.directories, ["/usr/local/share/old-app"]);
    assert_eq!(manifest.remove.len(), 4);
    assert!(!manifest.remove.is_empty());
}

#[test]
fn empty_manifest_has_no_removals() {
    let manifest = parse_overlay_manifest("version = 1\n").unwrap();
    assert_eq!(manifest.version, 1);
    assert!(manifest.remove.is_empty());
    assert_eq!(manifest.remove.len(), 0);
    let nested = parse_overlay_manifest(
        "version = 1\n[remove]\ndirectories = [\"/usr/local/share/a\", \"/usr/local/share/a/sub\"]\n",
    )
    .unwrap();
    assert_eq!(nested.remove.directories.len(), 2);
}

#[test]
fn rejects_versions_keys_types_and_malformed_toml() {
    for input in [
        "",
        "version = 2\n",
        "version = 0\n",
        "version = \"1\"\n",
        "version = 1.0\n",
        "version = true\n",
        "version = 1\nunknown = true\n",
        "version = 1\n[other]\nfiles = []\n",
        "version = 1\n[remove]\nother = []\n",
        "version = 1\nremove = []\n",
        "version = 1\n[remove]\nfiles = \"/etc/a\"\n",
        "version = 1\n[remove]\ndirectories = \"/usr/local/a\"\n",
        "version = 1\n[remove]\nfiles = [\"/etc/a\", 1]\n",
        "version = 1\n[remove]\nfiles = [\n",
        "version = 1\nversion = 1\n",
    ] {
        assert!(
            parse_overlay_manifest(input).is_err(),
            "unexpectedly accepted {input:?}"
        );
    }
}

#[test]
fn rejects_unsafe_and_obsolete_paths() {
    let fragments = [
        "/",
        "etc/obsolete.conf",
        "/etc/.",
        "/etc/./x",
        "/etc/../x",
        "/etc/\0x",
        "//etc/x",
        "/etc/x/",
        "/bin/sh",
        "/sbin/init",
        "/lib/libc.so",
        "/lib64/ld.so",
        "/libexec/tool",
    ];
    for path in fragments {
        let quoted = path.replace('\\', "\\\\").replace('\0', "\\u0000");
        let input = format!("version = 1\n[remove]\nfiles = [\"{quoted}\"]\n");
        assert!(
            parse_overlay_manifest(&input).is_err(),
            "unexpectedly accepted unsafe path {path:?}"
        );
    }
}

#[test]
fn rejects_duplicate_and_conflicting_declarations() {
    for input in [
        "version = 1\n[remove]\nfiles = [\"/etc/a\", \"/etc/a\"]\n",
        "version = 1\n[remove]\ndirectories = [\"/var/a\", \"/var/a\"]\n",
        "version = 1\n[remove]\nfiles = [\"/etc/a\"]\ndirectories = [\"/etc/a\"]\n",
        "version = 1\n[remove]\nfiles = [\"/etc/a\"]\ndirectories = [\"/etc/a/sub\"]\n",
    ] {
        let error = parse_overlay_manifest(input).unwrap_err().to_string();
        assert!(
            error.contains("duplicate") || error.contains("conflicting"),
            "{error}"
        );
    }
}

#[test]
fn loader_rejects_symlink_manifest() {
    let dir = tempfile::tempdir().unwrap();
    let manifest_path = dir.path().join(OVERLAY_MANIFEST_FILENAME);
    std::fs::write(&manifest_path, "version = 1\n").unwrap();
    assert!(load_overlay_manifest(dir.path()).unwrap().is_some());
    std::fs::remove_file(&manifest_path).unwrap();
    std::fs::write(dir.path().join("target.toml"), "version = 1\n").unwrap();
    std::os::unix::fs::symlink(dir.path().join("target.toml"), &manifest_path).unwrap();
    let error = load_overlay_manifest(dir.path()).unwrap_err().to_string();
    assert!(error.contains("symlink"), "{error}");
}
