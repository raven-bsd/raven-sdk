// SPDX-License-Identifier: BSD-3-Clause
use super::*;

#[test]
fn normalize_rejects_traversal_and_relative_paths() {
    assert_eq!(
        normalize_target("/usr/bin/raven-demo").unwrap(),
        "/usr/bin/raven-demo"
    );
    assert_eq!(normalize_target("/usr//bin/./x").unwrap(), "/usr/bin/x");
    assert!(normalize_target("usr/bin").is_err());
    assert!(normalize_target("/usr/../etc/passwd").is_err());
    assert!(normalize_target("/etc/\0x").is_err());
}
